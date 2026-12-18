//! Linux `/dev/uinput` virtual mouse & keyboard input injector.
//!
//! Translates PICO Connect desktop input events (`MotionEvent`, `MultiMotionEvent`,
//! `MultipleTouchEvent`, `InputDeviceEvent`) into Linux kernel evdev events so pointer
//! clicks, scrolling, and keyboard typing work on both Wayland (KDE Plasma) and X11!

use super::{
    display::{LogicalMonitorRect, fill_missing_display_rects},
    pointer::{LayoutBounds, Pointer, PointerBackend, point_with_bounds},
};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::proto::ps_rpc::{
    ControllerButtonEvent, SideType,
    pico_connect::{
        DisplayInfo, InputDeviceEvent, InputDeviceType, MotionEvent, MultiMotionActionMasked,
        MultiMotionEvent, MultipleTouchEvent, TouchEventType, XrShellInputButtonEvent,
    },
};

// Linux evdev constants
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0x00;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

// uinput ioctl numbers (x86_64 Linux)
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;

pub(super) const ABS_MAX: i32 = 32767;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    absinfo: InputAbsinfo,
}

#[repr(C)]
pub(super) struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

impl InputEvent {
    fn new(type_: u16, code: u16, value: i32) -> Self {
        Self {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        }
    }
}

/// uinput absolute pointer (KDE Plasma / X11): events go into the shared virtual
/// keyboard+mouse device's report, with hi-res wheel events plus whole notches.
#[derive(Default)]
struct UinputPointer {
    scroll_rem_x: f64,
    scroll_rem_y: f64,
}

impl PointerBackend for UinputPointer {
    fn native(&self) -> bool {
        false
    }
    fn reset_scroll(&mut self) {
        self.scroll_rem_x = 0.0;
        self.scroll_rem_y = 0.0;
    }
    fn absolute_norm(&mut self, batch: &mut Vec<InputEvent>, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        batch.push(InputEvent::new(
            EV_ABS,
            ABS_X,
            (x.clamp(0.0, 1.0) * ABS_MAX as f32) as i32,
        ));
        batch.push(InputEvent::new(
            EV_ABS,
            ABS_Y,
            (y.clamp(0.0, 1.0) * ABS_MAX as f32) as i32,
        ));
    }
    fn absolute(&mut self, batch: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
        self.absolute_norm(batch, x as f32 / w as f32, y as f32 / h as f32);
    }
    fn relative(&mut self, batch: &mut Vec<InputEvent>, dx: f64, dy: f64) {
        if dx != 0.0 {
            batch.push(InputEvent::new(EV_REL, REL_X, dx as i32));
        }
        if dy != 0.0 {
            batch.push(InputEvent::new(EV_REL, REL_Y, dy as i32));
        }
    }
    fn button(&mut self, batch: &mut Vec<InputEvent>, code: u16, down: bool) {
        batch.push(InputEvent::new(EV_KEY, code, i32::from(down)));
    }
    fn scroll(
        &mut self,
        batch: &mut Vec<InputEvent>,
        horizontal: bool,
        ticks: f64,
        _continuous: bool,
    ) {
        let (hi_code, lo_code) = if horizontal {
            (REL_HWHEEL_HI_RES, REL_HWHEEL)
        } else {
            (REL_WHEEL_HI_RES, REL_WHEEL)
        };
        let hi_res = (ticks * 120.0).round().clamp(-14_400.0, 14_400.0) as i32;
        if hi_res != 0 {
            batch.push(InputEvent::new(EV_REL, hi_code, hi_res));
        }
        let rem = if horizontal {
            &mut self.scroll_rem_x
        } else {
            &mut self.scroll_rem_y
        };
        *rem += ticks;
        let whole = rem.trunc();
        if whole.abs() >= 1.0 {
            *rem -= whole;
            batch.push(InputEvent::new(
                EV_REL,
                lo_code,
                (whole as i32).clamp(-120, 120),
            ));
        }
    }
}

/// Borrow the report as the kernel ABI bytes, without allocating or copying.
fn encode_report(events: &[InputEvent]) -> &[u8] {
    const _: () = assert!(
        std::mem::size_of::<InputEvent>()
            == std::mem::size_of::<libc::time_t>() + std::mem::size_of::<libc::suseconds_t>() + 8
    );
    // SAFETY: repr(C), initialized integer fields and no padding (asserted above).
    unsafe { std::slice::from_raw_parts(events.as_ptr().cast(), std::mem::size_of_val(events)) }
}

// PICO's MultipleTouchEvent has no contact ID. Use a single native contact
// rather than guessing identities from positions or event order.
struct Touchscreen {
    file: File,
    down: bool,
    id: i32,
    events: Vec<InputEvent>,
}

impl Touchscreen {
    /// The kernel's name for the device (`inputNN`), from `UI_GET_SYSNAME`.
    fn sysname(&self) -> Option<String> {
        let mut buf = [0u8; 64];
        // _IOC(_IOC_READ, 'U', 44, 64)
        let req: libc::c_ulong = (2 << 30) | (64 << 16) | (0x55 << 8) | 44;
        // SAFETY: the kernel writes at most 64 bytes into `buf`.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), req, buf.as_mut_ptr()) } < 0 {
            return None;
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8(buf[..len].to_vec()).ok()
    }

    fn open() -> std::io::Result<Self> {
        let file = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        let check = |rc| {
            if rc < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        unsafe {
            check(libc::ioctl(fd, 0x4004_556e_u64, 1))?; // UI_SET_PROPBIT, INPUT_PROP_DIRECT
            for kind in [EV_KEY, EV_ABS] {
                check(libc::ioctl(fd, UI_SET_EVBIT, i32::from(kind)))?;
            }
            check(libc::ioctl(fd, UI_SET_KEYBIT, 0x14a))?; // BTN_TOUCH
            for (code, maximum) in [
                (ABS_X, ABS_MAX),
                (ABS_Y, ABS_MAX),
                (0x2f, 0),
                (0x35, ABS_MAX),
                (0x36, ABS_MAX),
                (0x39, 65535),
            ] {
                let abs = UinputAbsSetup {
                    code,
                    absinfo: InputAbsinfo {
                        value: 0,
                        minimum: 0,
                        maximum,
                        fuzz: 0,
                        flat: 0,
                        resolution: 0,
                    },
                };
                check(libc::ioctl(fd, UI_SET_ABSBIT, i32::from(code)))?;
                check(libc::ioctl(fd, UI_ABS_SETUP, &abs))?;
            }
            let mut name = [0; 80];
            let label = b"PICO Connect Touchscreen";
            name[..label.len()].copy_from_slice(label);
            check(libc::ioctl(
                fd,
                UI_DEV_SETUP,
                &UinputSetup {
                    id: InputId {
                        bustype: 3,
                        vendor: 0x2d40,
                        product: 2,
                        version: 1,
                    },
                    name,
                    ff_effects_max: 0,
                },
            ))?;
            check(libc::ioctl(fd, UI_DEV_CREATE))?;
        }
        Ok(Self {
            file,
            down: false,
            id: 0,
            events: Vec::with_capacity(7),
        })
    }

    fn report(&mut self, action: i32, xy: Option<(f32, f32)>) {
        self.events.clear();
        let mut push = |type_, code, value| {
            self.events.push(InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_,
                code,
                value,
            })
        };
        match action {
            0 if !self.down && xy.is_some() => {
                self.down = true;
                self.id = (self.id + 1) & 65535;
                push(EV_KEY, 0x14a, 1);
                push(EV_ABS, 0x39, self.id);
            }
            1 | 3 if self.down => {
                self.down = false;
                push(EV_KEY, 0x14a, 0);
                push(EV_ABS, 0x39, -1);
            }
            2 if self.down && xy.is_some() => {}
            _ => return,
        }
        if let Some((x, y)) = xy.filter(|_| self.down) {
            let axis = |v: f32| (v.clamp(0., 1.) * ABS_MAX as f32).round() as i32;
            for (code, val) in [(0x35, x), (0x36, y), (ABS_X, x), (ABS_Y, y)] {
                push(EV_ABS, code, axis(val));
            }
        }
        push(EV_SYN, SYN_REPORT, 0);
        if let Err(e) = self.file.write_all(encode_report(&self.events)) {
            warn!(err = %e, "{}", crate::i18n::tr("touch report failed", "触摸报告发送失败"));
        }
    }
}

/// Bind the virtual touchscreen `inputNN` to `output` in KWin (`InputDevice.outputName`).
fn bind_touchscreen_to_output(sysname: &str, output: &str) {
    for _ in 0..30 {
        let event = std::fs::read_dir(format!("/sys/devices/virtual/input/{sysname}"))
            .ok()
            .and_then(|dir| {
                dir.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .find(|n| n.starts_with("event"))
            });
        if let Some(event) = event {
            let ok = std::process::Command::new("busctl")
                .args([
                    "--user",
                    "set-property",
                    "org.kde.KWin",
                    &format!("/org/kde/KWin/InputDevice/{event}"),
                    "org.kde.KWin.InputDevice",
                    "outputName",
                    "s",
                    output,
                ])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                debug!(device = %event, output, "{}", crate::i18n::tr("virtual touchscreen bound to its output", "虚拟触摸屏已绑定到对应显示器"));
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    warn!(
        sysname,
        output, "{}", crate::i18n::tr("could not bind the virtual touchscreen to its output (KWin DBus)", "无法将虚拟触摸屏绑定到对应显示器（KWin D-Bus）")
    );
}

fn panel_position(transform: &str, x: f32, y: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some(match transform {
        "Normal" => (x, y),
        "90" => (y, 1. - x),
        "180" => (1. - x, 1. - y),
        "270" => (1. - y, x),
        "Flipped" => (1. - x, y),
        "Flipped90" => (y, x),
        "Flipped180" => (x, 1. - y),
        "Flipped270" => (1. - y, 1. - x),
        _ => return None,
    })
}

fn scroll_motion(action: i32, axis: i32, value: i32) -> Option<(u16, i32)> {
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

fn motion_scroll_ticks(value: i32) -> f64 {
    if value.abs() <= 12 {
        f64::from(value)
    } else {
        (f64::from(value) / 120.0).clamp(-12.0, 12.0)
    }
}

const JOYSTICK_DEADZONE: f64 = 0.20;
/// `ControllerButtonEvent.state` bit of the A / X button (as the SteamVR driver reads it).
const CONTROLLER_AX_CLICK: u32 = 1 << 0;
pub const CONTROLLER_BUTTON_MASKS: [u32; 7] = [CONTROLLER_AX_CLICK, 1<<2, 1<<5, 1<<6, 1<<9, 1<<8, 1<<12];
// Linux input-event-codes.h: these are not KEY_CAMERA (launch camera).
pub const KEY_CAMERA_ACCESS_ENABLE: u16 = 0x24b;
pub const KEY_CAMERA_ACCESS_DISABLE: u16 = 0x24c;
pub const KEY_CAMERA_ACCESS_TOGGLE: u16 = 0x24d;
pub const KEY_TOUCHPAD_TOGGLE: u16 = 0x212;
const EXTRA_CONTROLLER_KEYS: [u16; 4] = [
    KEY_CAMERA_ACCESS_ENABLE, KEY_CAMERA_ACCESS_DISABLE, KEY_CAMERA_ACCESS_TOGGLE,
    KEY_TOUCHPAD_TOGGLE,
];

/// Preserve native/default behavior; 0 disables the button.
pub const BUTTON_NATIVE: u16 = u16::MAX;
fn valid_button_binding(code:u16)->bool {
    matches!(code, BUTTON_NATIVE | 0..=248 | 272..=274) || EXTRA_CONTROLLER_KEYS.contains(&code)
}
fn default_button_bindings()->[u16;7] { [BUTTON_NATIVE;7] }
const JOYSTICK_DOMINANT_THRESHOLD: f64 = 0.40;
const JOYSTICK_CROSS_SUPPRESS: f64 = 0.35;
const JOYSTICK_MAX_RATE_TICKS_PER_SEC: f64 = 18.0;
const JOYSTICK_ACCEL_DELAY_SECS: f64 = 0.15;
const JOYSTICK_ACCEL_RAMP_SECS: f64 = 1.15;
const JOYSTICK_ACCEL_MAX_DEFAULT: f64 = 5.0;
const JOYSTICK_ACCEL_DEFLECTION_THRESHOLD: f64 = 0.30;
const JOYSTICK_STALE_TIMEOUT: Duration = Duration::from_millis(300);
const NATIVE_SCROLL_SUPPRESS: Duration = Duration::from_millis(500);

/// Press-and-hold on the headset that is released without dragging becomes a right click.
/// The headset only forwards Android touch actions (down/move/up, see
/// `DesktopGLSurfaceView.h()`) and never a button state, so a long press can only be
/// recognised by timing here. Override the threshold with `PICO_LONG_PRESS_MS`.
const LONG_PRESS_MIN: Duration = Duration::from_millis(450);
/// Movement beyond this fraction of the display turns the press into a (left) drag. Pulling
/// a controller trigger or pinching jerks the ray by 1-4 % of the panel (measured), so the
/// first moments of a press allow more before a click becomes a drag.
const PRESS_SLOP: f32 = 0.025;
const PRESS_SLOP_EARLY: f32 = 0.05;
const PRESS_SLOP_EARLY_FOR: Duration = Duration::from_millis(150);
/// A synthesized click keeps the button down this long. Press and release in the same input
/// frame (a zero-length click) is dropped by KDE: quick trigger taps never clicked.
const CLICK_HOLD: Duration = Duration::from_millis(40);

/// Whether a press that moved `(dx, dy)` (display fractions) `held` after going down is a drag.
fn beyond_slop(held: Duration, dx: f32, dy: f32) -> bool {
    let slop = if held < PRESS_SLOP_EARLY_FOR {
        PRESS_SLOP_EARLY
    } else {
        PRESS_SLOP
    };
    dx.abs() > slop || dy.abs() > slop
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    /// Button still held; becomes a right click if held long enough, otherwise left.
    Pending,
    /// Left button is down and was reported to the host.
    LeftDown,
}

/// Match the physical trigger edge to the corresponding XRShell VIEW DOWN.
const CONTROLLER_EDGE_WINDOW: Duration = Duration::from_millis(250);
/// Bound an off-panel grab if the independent UP is lost or the
/// headset suspends controller reporting. Repeated seam packets cannot
/// renew this deadline without an actual contact on a mapped panel.
const CONTROLLER_SEAM_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct TriggerReport {
    timestamp_ms: i64,
    /// Arrival time of the physical rising edge, not the last sample.
    pressed_at: Option<Instant>,
}

#[derive(Clone, Copy)]
struct NativeRayOwner {
    side: usize,
    /// The one physical trigger press associated with this view contact.
    trigger_edge: Option<Instant>,
    /// Once UP/no-hit occurs, the independent trigger owns the remaining release.
    bridged: bool,
    deadline: Option<Instant>,
}

#[derive(Default)]
struct NativeControllerSeam {
    enabled: bool,
    trace: bool,
    trace_routes: [Option<bool>; 2],
    trace_triggers: [Option<(bool, bool)>; 2],
    reports: [Option<TriggerReport>; 2],
    owner: Option<NativeRayOwner>,
    // A seam-ended controller can still send a trailing view UP.
    retired_side: Option<usize>,
}

fn controller_ray_side(ev: &MotionEvent) -> Option<usize> {
    // XRShell's EventDispatcher adds 100000 to the device tag. Only
    // these controller rays have a matching ControllerButtonEvent.
    match ev.device_id {
        100001 => Some(0),
        100002 => Some(1),
        _ => None,
    }
}

impl NativeControllerSeam {
    fn pressed_at(&self, side: usize) -> Option<Instant> {
        self.reports[side].and_then(|report| report.pressed_at)
    }

    fn matching_edge(&self, side: usize, started: Instant) -> Option<Instant> {
        self.pressed_at(side).filter(|edge| {
            started.saturating_duration_since(*edge) <= CONTROLLER_EDGE_WINDOW
                && edge.saturating_duration_since(started) <= CONTROLLER_EDGE_WINDOW
        })
    }

    fn owner_held(&self, owner: NativeRayOwner) -> bool {
        owner.trigger_edge.is_some() && self.pressed_at(owner.side) == owner.trigger_edge
    }

    fn retire_owner(&mut self) {
        if let Some(owner) = self.owner.take().filter(|owner| owner.bridged) {
            self.retired_side = Some(owner.side);
        }
    }

    fn parked(&self) -> bool {
        self.owner.is_some_and(|owner| owner.deadline.is_some())
    }
}

/// Clock used for the press gesture. Tests replace it to drive time deterministically.
#[cfg(not(test))]
fn input_now() -> Instant {
    Instant::now()
}

#[cfg(test)]
fn input_now() -> Instant {
    TEST_NOW.with(|c| c.get())
}

#[cfg(test)]
thread_local! {
    static TEST_NOW: std::cell::Cell<Instant> = std::cell::Cell::new(Instant::now());
}

fn parse_long_press_ms(val: Option<&str>, default: Duration) -> Duration {
    val.and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .filter(|d| !d.is_zero())
        .unwrap_or(default)
}

fn map_joystick_axes(jx: f32, jy: f32, swapped_legacy: bool) -> (f32, f32) {
    if swapped_legacy { (-jy, -jx) } else { (jx, jy) }
}

/// Virtual binding slots follow the physical buttons, in up/down/left/right order.
pub const STICK_FIRST: usize = CONTROLLER_BUTTON_MASKS.len();
const STICK_ARROWS: [u16; 4] = [103, 108, 105, 106];
const BINDING_COUNT: usize = STICK_FIRST + STICK_ARROWS.len();
const STICK_CLICK: usize = 2;

#[derive(Clone, Copy)]
struct FlickTime {
    received: Instant,
    source_ms: i64,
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
    measured: std::sync::Arc<std::sync::OnceLock<[u64; 2]>>,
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
enum FlickPhase {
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
struct StickFlick {
    // Axis history may be invalidated by a profile edit while a click is held.
    last_report: Option<Instant>,
    enabled: bool,
    legacy_axes: bool,
    limits: Option<[u64; 2]>,
    phase: FlickPhase,
    last_source: Option<i64>,
    last_tap: Option<FlickTime>,
    blocked: u32,
    buttons: u32,
    calibration: Option<FlickCalibration>,
}

impl StickFlick {
    fn sample(&mut self, active: bool, x: f32, y: f32, now: FlickTime) -> Option<usize> {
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

    fn allow_scroll(&self) -> bool {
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

fn joystick_scroll_velocity_with_norm(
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
fn joystick_scroll_velocity(x: f32, y: f32, speed: f64, invert_y: bool) -> (f64, f64) {
    let (vx, vy, _) = joystick_scroll_velocity_with_norm(x, y, speed, invert_y, JOYSTICK_DEADZONE, 1.6, &[]);
    (vx, vy)
}

fn joystick_accel_multiplier(hold_secs: f64, norm: f64, accel_max: f64) -> f64 {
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

fn parse_joystick_invert(val: Option<&str>) -> bool {
    val != Some("0")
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
            _ if super::backend::primary().native_pointer() => Some(Self::OnInput),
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

fn is_modifier(code: u16) -> bool {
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

#[cfg(test)]
#[test]
fn desktop_input_tuning_bounds_and_defaults() {
    let defaults = DesktopInputTuning::default();
    assert_eq!(defaults.shared.scroll_speed, 1.0);
    assert_eq!(defaults.shared.swap_axes, None);
    assert_eq!(defaults.long_press_ms, 450);
    let tuning = DesktopInputTuning {
        shared: StickProfile { scroll_speed: f64::NAN, scroll_acceleration: 99.0, ..Default::default() },
        long_press_ms: 0,
        ..defaults.clone()
    }.normalized();
    assert_eq!(tuning.shared.scroll_speed, defaults.shared.scroll_speed);
    assert_eq!(tuning.shared.scroll_acceleration, 10.0);
    assert_eq!(tuning.long_press_ms, 100);
}

type RayPosition = (String, f32, f32);

#[derive(Default)]
enum StickRay {
    /// Some firmware sends stick reports without ever identifying its ray.
    #[default]
    Unreported,
    OnPanel(RayPosition),
    Outside,
}

#[derive(Default)]
struct DesktopStickFocus {
    hands: [StickRay; 2],
    untagged: StickRay,
    motion_ms: [i64; 3],
    /// Centered per the last independent sample, not a value recovered from a view event.
    centered: [Option<bool>; 2],
    streams: Option<std::collections::HashSet<String>>,
}

impl DesktopStickFocus {
    fn outside(&self, side: usize) -> bool {
        match self.hands[side] {
            StickRay::Outside => true,
            StickRay::OnPanel(_) => false,
            StickRay::Unreported => match self.untagged {
                StickRay::Outside => true,
                StickRay::OnPanel(_) => false,
                StickRay::Unreported => matches!(self.hands[1 - side], StickRay::Outside),
            },
        }
    }

    fn aimed_position(&self, side: usize) -> Option<RayPosition> {
        match &self.hands[side] {
            StickRay::OnPanel(hit) => Some(hit.clone()),
            StickRay::Unreported if matches!(self.untagged, StickRay::Unreported) => {
                if let StickRay::OnPanel(hit) = &self.hands[1 - side] {
                    Some(hit.clone())
                } else {
                    None
                }
            }
            _ => None, // Preserve legacy shared aim across all three pointer packet types.
        }
    }

    fn streamed(&self, id: &str) -> bool {
        self.streams.as_ref().is_none_or(|ids| ids.contains(id))
    }
}

struct JoystickScroller {
    enabled: bool,
    profiles: [StickProfile; 2],
    active_hand: Option<usize>,
    left_enabled: bool,
    right_enabled: bool,
    left: Option<(f32, f32, Instant)>,
    right: Option<(f32, f32, Instant)>,
    last_tick: Option<Instant>,
    accel_started: Option<Instant>,
    last_dir: Option<(f64, f64)>,
    last_native_scroll: Option<Instant>,
    scrolling: bool,
    /// Wheel notches owed per axis (horizontal, vertical): the stick scrolls like a mouse
    /// wheel, whole notches at a rate set by how far it is pushed.
    wheel_acc: (f64, f64),
}

impl JoystickScroller {
    fn from_env() -> Self {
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
    fn take_notches(acc: &mut f64, v: f64, dt: f64) -> f64 {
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

    fn note_native_scroll(&mut self, now: Instant) {
        self.last_native_scroll = Some(now);
        self.reset_accel();
    }

    fn reset_accel(&mut self) {
        self.accel_started = None;
        self.last_dir = None;
    }

    fn update_hand(&mut self, hand: SideType, active: bool, x: f32, y: f32, now: Instant) {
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

    fn pick_velocity_with_norm(&self, now: Instant) -> Option<(usize, f64, f64, f64)> {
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

    fn pick_velocity(&self, now: Instant) -> (f64, f64) {
        self.pick_velocity_with_norm(now).map_or((0.,0.), |(_,x,y,_)| (x,y))
    }

    fn tick_velocity(&mut self, now: Instant) -> (f64, f64) {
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

    fn is_active_at(&self, now: Instant) -> bool {
        if !self.enabled {
            return false;
        }
        if self.scrolling {
            return true;
        }
        let (vx, vy) = self.pick_velocity(now);
        vx != 0.0 || vy != 0.0
    }

    fn clear_hand(&mut self, side: usize) {
        if side == 0 { self.left = None; } else { self.right = None; }
        if self.active_hand == Some(side) {
            self.active_hand = None;
            self.last_tick = None;
            self.wheel_acc = (0., 0.);
            self.reset_accel();
        }
    }

    fn clear_sticks(&mut self) {
        self.active_hand = None;
        self.left = None;
        self.right = None;
        self.last_tick = None;
        self.reset_accel();
    }
}

/// Default Linux evdev keycode for the controller/HMD Back button (`KEY_ESC`).
pub const DEFAULT_BACK_BUTTON_KEYCODE: u16 = 1;

/// `XRShellInputButtonEvent.button_id` for the controller/HMD Back button
/// (`ButtonController::getName()` in `libxrshell.so`: 10000=confirm, 10001=back,
/// 10002=menu, 10003=joystick, 10004=trigger, 10005=grip).
pub const XR_SHELL_BUTTON_BACK: i32 = 10001;

/// Linux evdev KEY_F13 through KEY_F24.
pub const EXTENDED_FUNCTION_KEYS: [(u16, &str); 12] = [
    (183, "F13"), (184, "F14"), (185, "F15"), (186, "F16"),
    (187, "F17"), (188, "F18"), (189, "F19"), (190, "F20"),
    (191, "F21"), (192, "F22"), (193, "F23"), (194, "F24"),
];

/// Parse a user-supplied key name or Linux evdev keycode for the controller Back button mapping.
///
/// Accepts `"esc"`/`"escape"` (default), `"none"`/`"off"`/`"disabled"` to disable, common key
/// names (with or without a `KEY_` prefix, case-insensitive), or a numeric evdev keycode
/// (`1..=248`).
pub fn parse_back_button_key(raw: &str) -> Result<Option<u16>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("key name cannot be empty (use 'esc' or 'none')".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let norm = lower.strip_prefix("key_").unwrap_or(lower.as_str());
    if let Some(&(code, _)) = EXTENDED_FUNCTION_KEYS.iter()
        .find(|(_, label)| label.eq_ignore_ascii_case(norm))
    {
        return Ok(Some(code));
    }
    match norm {
        "none" | "off" | "disable" | "disabled" => return Ok(None),
        "esc" | "escape" => return Ok(Some(1)),
        "backspace" => return Ok(Some(14)),
        "tab" => return Ok(Some(15)),
        "enter" | "return" => return Ok(Some(28)),
        "space" => return Ok(Some(57)),
        "capslock" => return Ok(Some(58)),
        "back" | "browser_back" => return Ok(Some(158)),
        "forward" => return Ok(Some(159)),
        "home" => return Ok(Some(102)),
        "end" => return Ok(Some(107)),
        "pageup" | "pgup" => return Ok(Some(104)),
        "pagedown" | "pgdn" => return Ok(Some(109)),
        "insert" | "ins" => return Ok(Some(110)),
        "delete" | "del" => return Ok(Some(111)),
        "left" => return Ok(Some(105)),
        "right" => return Ok(Some(106)),
        "up" => return Ok(Some(103)),
        "down" => return Ok(Some(108)),
        "leftctrl" | "lctrl" | "ctrl" => return Ok(Some(29)),
        "rightctrl" | "rctrl" => return Ok(Some(97)),
        "leftshift" | "lshift" | "shift" => return Ok(Some(42)),
        "rightshift" | "rshift" => return Ok(Some(54)),
        "leftalt" | "lalt" | "alt" => return Ok(Some(56)),
        "rightalt" | "ralt" => return Ok(Some(100)),
        "leftmeta" | "lmeta" | "meta" | "super" | "win" => return Ok(Some(125)),
        "rightmeta" | "rmeta" => return Ok(Some(126)),
        "minus" | "-" => return Ok(Some(12)),
        "equal" | "=" => return Ok(Some(13)),
        "leftbrace" | "[" => return Ok(Some(26)),
        "rightbrace" | "]" => return Ok(Some(27)),
        "semicolon" | ";" => return Ok(Some(39)),
        "apostrophe" | "'" => return Ok(Some(40)),
        "grave" | "`" => return Ok(Some(41)),
        "backslash" | "\\" => return Ok(Some(43)),
        "comma" | "," => return Ok(Some(51)),
        "dot" | "." => return Ok(Some(52)),
        "slash" | "/" => return Ok(Some(53)),
        "pause" => return Ok(Some(119)),
        "sysrq" | "printscreen" => return Ok(Some(99)),
        "scrolllock" => return Ok(Some(70)),
        "f1" => return Ok(Some(59)),
        "f2" => return Ok(Some(60)),
        "f3" => return Ok(Some(61)),
        "f4" => return Ok(Some(62)),
        "f5" => return Ok(Some(63)),
        "f6" => return Ok(Some(64)),
        "f7" => return Ok(Some(65)),
        "f8" => return Ok(Some(66)),
        "f9" => return Ok(Some(67)),
        "f10" => return Ok(Some(68)),
        "f11" => return Ok(Some(87)),
        "f12" => return Ok(Some(88)),
        "a" => return Ok(Some(30)),
        "b" => return Ok(Some(48)),
        "c" => return Ok(Some(46)),
        "d" => return Ok(Some(32)),
        "e" => return Ok(Some(18)),
        "f" => return Ok(Some(33)),
        "g" => return Ok(Some(34)),
        "h" => return Ok(Some(35)),
        "i" => return Ok(Some(23)),
        "j" => return Ok(Some(36)),
        "k" => return Ok(Some(37)),
        "l" => return Ok(Some(38)),
        "m" => return Ok(Some(50)),
        "n" => return Ok(Some(49)),
        "o" => return Ok(Some(24)),
        "p" => return Ok(Some(25)),
        "q" => return Ok(Some(16)),
        "r" => return Ok(Some(19)),
        "s" => return Ok(Some(31)),
        "t" => return Ok(Some(20)),
        "u" => return Ok(Some(22)),
        "v" => return Ok(Some(47)),
        "w" => return Ok(Some(17)),
        "x" => return Ok(Some(45)),
        "y" => return Ok(Some(21)),
        "z" => return Ok(Some(44)),
        // Note: numeric "0".."9" are handled as evdev keycodes below if someone passes raw
        // evdev numbers, so only "KEY_0".."KEY_9" map to digit keys here.
        _ => {}
    }
    if let Some(digit) = lower.strip_prefix("key_") {
        match digit {
            "0" => return Ok(Some(11)),
            "1" => return Ok(Some(2)),
            "2" => return Ok(Some(3)),
            "3" => return Ok(Some(4)),
            "4" => return Ok(Some(5)),
            "5" => return Ok(Some(6)),
            "6" => return Ok(Some(7)),
            "7" => return Ok(Some(8)),
            "8" => return Ok(Some(9)),
            "9" => return Ok(Some(10)),
            _ => {}
        }
    }
    if let Ok(code) = trimmed.parse::<u16>()
        && (1..=248).contains(&code)
    {
        return Ok(Some(code));
    }
    Err(format!(
        "unsupported back-button key '{trimmed}' (expected e.g. esc, backspace, back, enter, space, tab, f1-f24, a-z, KEY_0-KEY_9, evdev keycode 1..=248, or none)"
    ))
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
    fn has_explicit_output(&self, env_touch_output: Option<&str>) -> bool {
        self.output.as_deref().is_some_and(|s| !s.trim().is_empty())
            || env_touch_output.is_some_and(|s| !s.trim().is_empty())
    }

    fn is_explicitly_requested(&self, _env_touch_output: Option<&str>) -> bool {
        match self.enabled {
            Some(true) => true,
            Some(false) => false,
            None => self.has_explicit_output(None),
        }
    }

    /// Native touch is opt-in: only `--touch` / `--touch-output` (`Some(true)`) enables it.
    /// `PICO_TOUCH_OUTPUT` only picks the target output and no longer switches touch on by
    /// itself, so a leftover variable can never hijack the mouse pointer unexpectedly.
    fn should_enable(&self, _native_pointer: bool, _env_touch_output: Option<&str>) -> bool {
        self.enabled.unwrap_or_else(|| self.has_explicit_output(None))
    }

    fn adaptive(&self, env: Option<&str>) -> bool {
        self.output.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .or_else(|| env.map(str::trim).filter(|s| !s.is_empty()))
            .is_some_and(|s| s.eq_ignore_ascii_case("auto"))
    }

    fn resolve_output(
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
    file: Option<File>,
    pointer: Box<dyn PointerBackend>,
    outputs: HashMap<String, String>,
    rects: HashMap<String, LogicalMonitorRect>,
    bounds: Option<LayoutBounds>,
    /// Per-display horizontal scale (`(content_w + pad_right) / content_w`) applied
    /// when the encoded video stream has right-side black padding for encoder CTU
    /// alignment, so HMD `[0, 1]` stream coordinates map back to `[0, 1]` on the
    /// unpadded desktop/panel.
    stream_x_scales: HashMap<String, f32>,
    /// uinput path: the displays `rects` were filled from, the layout cache generation they
    /// came from, and when a background refresh was last requested. Outputs that are not
    /// shared with the headset (e.g. the HMD's own DP output toggling for DP-VR) still move
    /// the workspace, so the layout is re-checked while the pointer is in use.
    layout_displays: Vec<DisplayInfo>,
    layout_gen: u64,
    layout_checked: Option<std::time::Instant>,
    /// Explicit selection or environment override; otherwise follow the current backend/mode.
    cursor_policy: Option<CursorPolicy>,
    /// Latest valid position aimed by the headset (display id + normalized x/y).
    /// Updated from hover events even in OnInput mode, so joystick scrolling
    /// tracks the headset ray without moving the host cursor during passive hover.
    last_aim: Option<(String, f32, f32)>,
    joystick: JoystickScroller,
    stick_focus: DesktopStickFocus,
    last_scroll_log: Option<(Instant, u8, i32, i32)>,
    touch_config: TouchConfig,
    touch: Option<Touchscreen>,
    touch_target: Option<(String, String)>,
    /// Press-and-hold gesture recogniser for the headset pointer (`None` = no press).
    press: Option<(Press, Instant, f32, f32, String)>,
    native_seam: NativeControllerSeam,
    /// Buttons actually sent to the pointer, including raw mouse/multi-motion
    /// paths which do not go through the headset press recogniser.
    pointer_buttons: u8,
    /// Button of a synthesized click still held, and when to release it.
    click_release: Option<(u16, Instant)>,
    /// A / X held per hand (bit 0 left, bit 1 right): the right mouse button.
    ax_held: u8,
    // Empty = native, [0] = disabled, otherwise an ordered chord.
    controller_bindings: [[Vec<u16>; BINDING_COUNT]; 2],
    flick: [StickFlick; 2],
    // Per physical button held mapping. Multiple buttons mapped to the same
    // key share one logical press; release only after the last owner.
    controller_held: [[Vec<u16>; BINDING_COUNT]; 2],
    /// Touch input mode (KDE): presses become touches, on one virtual touchscreen per output
    /// (KWin maps a touchscreen to a single output), keyed by output name with the output's
    /// transform. By default the headset draws its own cursor in this mode.
    /// `None` when off.
    kde_touch: Option<HashMap<String, (Touchscreen, String)>>,
    long_press_min: Duration,
    back_button_key: Option<u16>,
    back_button_down: bool,
    // The physical keyboard and PicoIME can hold the same Linux key concurrently.
    headset_keys: std::collections::HashSet<(InputDeviceType, u16)>,
    /// Coalesce all events of one input report into a single uinput write.
    /// A click otherwise costs one write for the button, one per axis and one
    /// for SYN_REPORT, adding avoidable syscall latency to the control path.
    pending: Vec<InputEvent>,
}

impl VirtualInputDevice {
    pub fn try_open() -> Self {
        Self::try_open_with_touch(TouchConfig::default())
    }

    pub fn try_open_with_touch(touch_config: TouchConfig) -> Self {
        let backend = super::backend::primary();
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
        let file = Self::create_uinput(native.is_none())
            .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("uinput unavailable", "uinput 不可用")))
            .ok();
        let pointer: Box<dyn PointerBackend> = match native {
            Some(p) => {
                info!(
                    backend = backend.name(),
                    "{}",
                    crate::i18n::tr("desktop mouse uses the Wayland virtual pointer", "桌面鼠标使用 Wayland 虚拟指针")
                );
                Box::new(p)
            }
            None => Box::new(UinputPointer::default()),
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

    fn with_backend(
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
            stick_focus: DesktopStickFocus::default(),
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

    fn apply_input_config(&mut self, tuning: &DesktopInputTuning, calibration: Option<FlickCalibration>) {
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
    fn keyboard_owned(&self, code:u16)->bool {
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
        let backend = super::backend::primary();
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
            self.rects = super::display::detect_logical_rects_bounded(Duration::from_millis(400));
            self.layout_gen = super::display::cached_logical_rects().0;
            self.layout_displays = displays.to_vec();
            self.layout_checked = Some(std::time::Instant::now());
            fill_missing_display_rects(&mut self.rects, displays);
        }
        self.bounds = LayoutBounds::from_rects(&self.rects);
        let rebound: Vec<_> = previous_outputs
            .keys()
            .filter(|id| {
                previous_outputs.get(*id) != self.outputs.get(*id)
                    || (self.pointer.native()
                        && self.outputs.get(*id).is_some_and(|name| !self.rects.contains_key(name)))
            })
            .cloned()
            .collect();
        self.invalidate_stick_rays(|id| rebound.iter().any(|old| old == id));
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
    fn refresh_touchscreens(&mut self) {
        let Some(screens) = self.kde_touch.as_mut() else {
            return;
        };
        let wanted: std::collections::HashSet<String> = self.outputs.values().cloned().collect();
        screens.retain(|name, _| wanted.contains(name));
        let backend = super::backend::primary();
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

    fn native_touch(&mut self, id: &str, action: i32, x: f32, y: f32) -> bool {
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

    fn create_uinput(mouse: bool) -> anyhow::Result<File> {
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
    fn emit(&mut self, type_: u16, code: u16, value: i32) {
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

    fn sync(&mut self) {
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

    fn move_abs_norm(&mut self, x_norm: f32, y_norm: f32) {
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
    fn hover(&mut self, id: &str, x: f32, y: f32) {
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
    fn sync_layout(&mut self) {
        // Only once `set_layout` has established a uinput layout.
        let Some(checked) = self.layout_checked.filter(|_| !self.pointer.native()) else {
            return;
        };
        let now = std::time::Instant::now();
        if now.duration_since(checked) >= Duration::from_secs(2) {
            self.layout_checked = Some(now);
            super::display::request_logical_rects_refresh();
        }
        let (gen_, rects) = super::display::cached_logical_rects();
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

    fn mapped_aim(&self, id: &str, x: f32, y: f32) -> Option<(u32, u32, u32, u32)> {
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

    fn aim(&mut self, id: &str, x: f32, y: f32) -> bool {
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
    fn reaim_last_position(&mut self) -> bool {
        let Some((id, x, y)) = self.last_aim.clone() else {
            return false;
        };
        self.aim(&id, x, y)
    }

    // Keyboard reports carry no coordinates. In OnInput mode commit the latest
    // ray in a separate pointer frame *before* the actual key down. Never use
    // the unmapped uinput fallback for an unknown or retired screen.
    fn reaim_for_key(&mut self, code: u16) -> bool {
        self.reaim_for_key_at(code, None)
    }

    fn reaim_for_key_at(&mut self, code: u16, position: Option<&RayPosition>) -> bool {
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
        let Some((id, x, y)) = position.or(self.last_aim.as_ref()) else { return false };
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

    fn stop_smooth_scroll(&mut self) {
        self.pointer.stop_smooth_scroll();
    }

    fn emit_scroll_ticks(&mut self, horizontal: bool, ticks: f64, continuous: bool) {
        if !ticks.is_finite() || ticks.abs() < 1e-4 {
            return;
        }
        self.pointer
            .scroll(&mut self.pending, horizontal, ticks, continuous);
    }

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

    fn should_log_scroll(&mut self, kind: u8, a: i32, b: i32) -> bool {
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

    /// Stream retirement does not necessarily remove the output from the compositor layout.
    pub(crate) fn set_stick_streams<'a>(&mut self, ids: impl Iterator<Item = &'a String>) {
        let ids: std::collections::HashSet<_> = ids.cloned().collect();
        self.invalidate_stick_rays(|id| !ids.contains(id));
        self.stick_focus.streams = Some(ids);
    }

    fn invalidate_stick_rays(&mut self, retired: impl Fn(&str) -> bool) {
        let before = [0, 1].map(|side| self.stick_focus.outside(side));
        for ray in self.stick_focus.hands.iter_mut().chain([&mut self.stick_focus.untagged]) {
            if matches!(ray, StickRay::OnPanel((id, ..)) if retired(id)) {
                *ray = StickRay::Outside;
            }
        }
        self.apply_stick_focus_transition(before);
    }

    fn apply_stick_focus_transition(&mut self, before: [bool; 2]) {
        for (side, was_outside) in before.into_iter().enumerate() {
            let outside = self.stick_focus.outside(side);
            if outside == was_outside {
                continue;
            }
            if outside {
                let ended_scroll = self.joystick.active_hand == Some(side) && self.joystick.scrolling;
                self.joystick.clear_hand(side);
                if ended_scroll {
                    self.stop_smooth_scroll();
                    self.pointer.reset_scroll();
                    self.joystick.scrolling = false;
                    self.sync();
                }
                let flick = &mut self.flick[side];
                flick.phase = FlickPhase::WaitForCenter;
                flick.last_source = None;
                flick.blocked |= flick.buttons & CONTROLLER_BUTTON_MASKS[STICK_CLICK];
                self.set_controller_binding(side, STICK_CLICK, false);
            } else {
                self.flick[side].phase = match self.stick_focus.centered[side] {
                    // A change-driven controller need not report center again.
                    Some(true) => FlickPhase::Ready(FlickTime {
                        received: Instant::now(), source_ms: 0,
                    }),
                    // Resume ordinary scrolling, not a shortcut begun outside.
                    Some(false) => FlickPhase::Scroll,
                    None => FlickPhase::WaitForCenter,
                };
            }
        }
    }

    fn observe_stick_ray(&mut self, ev: &MotionEvent, x: f32, axis_report: bool) {
        let side = controller_ray_side(ev);
        if side.is_none() && (ev.device_id != 0 || axis_report) {
            return; // Bare hands and ordinary wheels do not identify a controller ray.
        }
        let no_contact = matches!(ev.action_event, 4 | 10);
        if !no_contact && !axis_report && !matches!(ev.action_event, 0 | 2 | 7 | 9) {
            return; // A view UP alone does not imply that panel focus has left.
        }
        let coordinates_ok = (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&ev.normalized_y);
        let stream_ok = self.stick_focus.streams.as_ref().map_or_else(
            || self.outputs.contains_key(&ev.display_id),
            |ids| ids.contains(&ev.display_id),
        );
        if axis_report && (!stream_ok || !coordinates_ok || (x == 0.0 && ev.normalized_y == 0.0)) {
            return; // A delta-only scroll is never a hit, a miss, or a focus transition.
        }
        if !no_contact && ev.display_id.is_empty() && coordinates_ok {
            return; // Missing target metadata is not a departure.
        }
        // Headset panel focus is independent of whether the compositor has mapped its output yet.
        let hit = !no_contact && stream_ok && coordinates_ok;
        let before = [0, 1].map(|side| self.stick_focus.outside(side));
        let slot = side.unwrap_or(2);
        if ev.timestamp_ms > 0 && ev.timestamp_ms < self.stick_focus.motion_ms[slot] {
            return;
        }
        let ray = if let Some(side) = side {
            &mut self.stick_focus.hands[side]
        } else {
            &mut self.stick_focus.untagged
        };
        if (no_contact || !stream_ok)
            && !ev.display_id.is_empty()
            && matches!(ray, StickRay::OnPanel((id, ..)) if id != &ev.display_id)
        {
            return; // Late exit or packet from a retired panel after a valid re-entry.
        }
        if ev.timestamp_ms > 0 {
            self.stick_focus.motion_ms[slot] = ev.timestamp_ms;
        }
        if hit && let StickRay::OnPanel((id, last_x, last_y)) = ray && *id == ev.display_id {
            *last_x = x;
            *last_y = ev.normalized_y;
            return;
        }
        *ray = if hit {
            StickRay::OnPanel((ev.display_id.clone(), x, ev.normalized_y))
        } else {
            StickRay::Outside
        };
        self.apply_stick_focus_transition(before);
    }

    fn set_controller_binding(&mut self, side: usize, slot: usize, down: bool) {
        let configured = &self.controller_bindings[side][slot];
        let held = !self.controller_held[side][slot].is_empty();
        if down == held { return; }
        let stick = slot == STICK_CLICK || slot >= STICK_FIRST;
        if down {
            let keys = match configured.as_slice() {
                [] if slot == 0 => vec![BTN_RIGHT],
                [] | [0] => return,
                _ => configured.clone(),
            };
            let stick_target = stick.then(|| self.stick_focus.aimed_position(side)).flatten();
            let mut aimed = false;
            for &code in &keys {
                if !self.keyboard_owned(code) {
                    if (BTN_LEFT..=BTN_MIDDLE).contains(&code) {
                        // Flush keyboard modifiers before native compositor pointer events.
                        self.sync();
                        if !aimed {
                            aimed = match &stick_target {
                                Some((id, x, y)) => self.aim(id, *x, *y),
                                None => self.reaim_last_position(),
                            };
                        }
                    } else if !aimed {
                        aimed = self.reaim_for_key_at(code, stick_target.as_ref());
                    }
                    self.emit(EV_KEY, code, 1);
                }
            }
            self.controller_held[side][slot] = keys;
        } else {
            let keys = std::mem::take(&mut self.controller_held[side][slot]);
            for code in keys.into_iter().rev() {
                // A stick binding can share BTN_LEFT with an independent
                // trigger drag. Retiring that binding must not drop the drag.
                let trigger_drag = stick && code == BTN_LEFT
                    && matches!(self.press.as_ref(), Some((Press::LeftDown, ..)));
                if !trigger_drag && !self.keyboard_owned(code) {
                    self.emit(EV_KEY, code, 0);
                }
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
        let outside = self.stick_focus.outside(side);
        let centered = (ev.active && ev.joystick_x.is_finite() && ev.joystick_y.is_finite())
            .then_some(ev.joystick_x.abs().max(ev.joystick_y.abs()) <= 0.18);
        self.stick_focus.centered[side] = centered;
        let stick_active = ev.active && !outside;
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
        if outside {
            self.flick[side].blocked |= self.flick[side].buttons & CONTROLLER_BUTTON_MASKS[STICK_CLICK];
        }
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
        if let Some(slot) = self.flick[side].sample(stick_active, ev.joystick_x, ev.joystick_y, sample) {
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
        self.joystick.update_hand(hand, stick_active, sx, sy, now);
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

    fn expire_stick_clicks(&mut self, now: Instant) {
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
            if let Some(side) = self.joystick.active_hand
                && !self.native_seam.owner.is_some_and(|owner| owner.side != side)
            {
                if let Some((id, x, y)) = self.stick_focus.aimed_position(side) {
                    self.aim(&id, x, y);
                } else if self.last_aim.as_ref().is_some_and(|(id, ..)| self.stick_focus.streamed(id)) {
                    self.reaim_last_position();
                }
            }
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
        self.invalidate_stick_rays(|_| true);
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

    pub(crate) fn trace_seam_controller_ingress(&mut self, stream: bool, accepted: bool) {
        if !self.native_seam.trace {
            return;
        }
        let route = usize::from(stream);
        if self.native_seam.trace_routes[route] == Some(accepted) {
            return;
        }
        self.native_seam.trace_routes[route] = Some(accepted);
        tracing::info!(target: "pico_connect_linux::input_seam", kind = "controller_ingress",
            transport = if stream { "tracking" } else { "switch" }, accepted);
    }

    fn record_seam_trigger(&mut self, side: usize, ev: &ControllerButtonEvent) {
        let held = ev.active && ev.state & CONTROLLER_BUTTON_MASKS[3] != 0;
        if self.native_seam.trace && self.native_seam.trace_triggers[side] != Some((ev.active, held)) {
            self.native_seam.trace_triggers[side] = Some((ev.active, held));
            tracing::info!(target: "pico_connect_linux::input_seam", kind = "trigger_state",
                hand = if side == 0 { "left" } else { "right" }, active = ev.active, held);
        }
        if !self.native_seam.enabled {
            return;
        }
        let now = input_now();
        self.expire_seam_drag(now);
        if ev.timestamp_ms > 0
            && self.native_seam.reports[side].is_some_and(|report| report.timestamp_ms >= ev.timestamp_ms)
        {
            return; // stale or duplicate sample, including from another transport
        }
        let pressed_at = held.then(|| self.native_seam.pressed_at(side).unwrap_or(now));
        self.native_seam.reports[side] = Some(TriggerReport { timestamp_ms: ev.timestamp_ms, pressed_at });
        if let Some(mut owner) = self.native_seam.owner.filter(|owner| owner.side == side) {
            if owner.trigger_edge.is_none()
                && let Some((_, started, ..)) = &self.press
            {
                owner.trigger_edge = self.native_seam.matching_edge(side, *started);
                self.native_seam.owner = Some(owner);
            }
            if owner.bridged && !self.native_seam.owner_held(owner) {
                self.finish_seam_drag("trigger released or inactive");
            }
        }
    }

    fn finish_seam_drag(&mut self, reason: &'static str) {
        self.trace_seam_boundary(reason);
        self.native_seam.retire_owner();
        if self.press.take().is_some_and(|(state, ..)| state == Press::LeftDown) {
            self.emit(EV_KEY, BTN_LEFT, 0);
            self.sync();
            debug!(reason, "niri controller seam drag finished");
        }
    }

    fn expire_seam_drag(&mut self, now: Instant) {
        if self.native_seam.owner.is_some_and(|owner| owner.deadline.is_some_and(|stop| now >= stop)) {
            self.finish_seam_drag("gap deadline elapsed");
        }
    }

    /// XRShell synthesizes a per-window UP/DOWN while the trigger is physically
    /// held. Its independent desktop controller sender sends state changes,
    /// not idle heartbeats: it compares the controls (not the timestamp) and
    /// also emits when a stick is deflected. Qualify the rising edge once,
    /// then bound each off-panel gap, rather than expiring an unchanged hold.
    fn route_controller_seam(&mut self, ev: &MotionEvent, x: f32) -> bool {
        if !self.native_seam.enabled {
            return false;
        }
        let now = input_now();
        self.expire_seam_drag(now);
        let source = controller_ray_side(ev);
        if source.is_some() && source == self.native_seam.retired_side {
            match ev.action_event {
                0 => self.native_seam.retired_side = None,
                1 => return true, // Late view UP after release, cancel, or watchdog.
                _ => {}
            }
        }
        let Some(mut owner) = self.native_seam.owner else {
            return false;
        };
        if source != Some(owner.side) {
            // Protect a confirmed physical contact from other rays. Without a
            // matching report, leave the original pointer path in charge.
            // A source-less CANCEL still cancels the device's whole gesture.
            return self.native_seam.owner_held(owner)
                && matches!(ev.action_event, 0..=4 | 7 | 9 | 10)
                && !(ev.device_id == 0 && ev.action_event == 3);
        }
        let Some((Press::LeftDown, ..)) = &self.press else {
            return false;
        };
        let mapped = self.mapped_aim(&ev.display_id, x, ev.normalized_y).is_some();
        if owner.deadline.is_some() && matches!(ev.action_event, 0 | 2) && mapped {
            // Only an actual contact, not passive hover, ends a gap.
            owner.deadline = None;
            self.native_seam.owner = Some(owner);
            self.trace_seam_boundary("contact_resumed");
            if ev.action_event == 0 {
                // Re-entry DOWN continues the existing grab, never re-presses.
                if self.aim(&ev.display_id, x, ev.normalized_y) {
                    self.sync();
                }
                return true;
            }
        } else if ev.action_event == 0 && owner.deadline.is_some() {
            return true; // Still no mapped contact position.
        }
        let no_hit = matches!(ev.action_event, 4 | 10) || (ev.action_event == 2 && !mapped);
        if (ev.action_event == 1 || no_hit) && self.native_seam.owner_held(owner) {
            if owner.deadline.is_none() {
                owner.deadline = Some(now + CONTROLLER_SEAM_TIMEOUT);
                self.trace_seam_boundary("gap_retained");
            }
            owner.bridged = true;
            self.native_seam.owner = Some(owner);
            return true;
        }
        false
    }

    fn trace_controller_seam_motion(&self, ev: &MotionEvent, x: f32) {
        if !self.native_seam.trace || !matches!(ev.action_event, 0 | 1 | 3 | 4 | 9 | 10) {
            return;
        }
        let (source, side) = match ev.device_id {
            100001 => ("controller_left", Some(0)),
            100002 => ("controller_right", Some(1)),
            100003 | 100004 => ("hand", None),
            100000 => ("headset", None),
            0 => ("untagged", None),
            _ => ("other", None),
        };
        let phase = match &self.press {
            Some((Press::Pending, ..)) => "pending",
            Some((Press::LeftDown, ..)) => "drag",
            None => "idle",
        };
        let panel = if ev.display_id.is_empty() {
            "missing"
        } else if self.outputs.contains_key(&ev.display_id) {
            "known"
        } else {
            "unmapped"
        };
        let report_present = side.is_some_and(|side| self.native_seam.reports[side].is_some());
        let matched_trigger = self.native_seam.owner.is_some_and(|owner| {
            Some(owner.side) == side && self.native_seam.owner_held(owner)
        });
        tracing::info!(target: "pico_connect_linux::input_seam", kind = "motion",
            source, action = ev.action_event, panel,
            mapped = self.mapped_aim(&ev.display_id, x, ev.normalized_y).is_some(),
            phase, report_present, matched_trigger, parked = self.native_seam.parked());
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
            // Some versions send the next positioned scroll instead of HOVER_ENTER.
            self.observe_stick_ray(ev, x, true);
            if let Some(side) = controller_ray_side(ev)
                && (self.stick_focus.outside(side)
                    || (ev.timestamp_ms > 0 && ev.timestamp_ms < self.stick_focus.motion_ms[side])
                    || (!ev.display_id.is_empty() && !self.stick_focus.streamed(&ev.display_id)))
            {
                return;
            }
            // Scrolling is independent of hover/touch mode. Some packets carry only
            // the axis delta: do not require a usable absolute position in that case.
            if self.outputs.contains_key(&ev.display_id)
                || ev.display_id.is_empty()
                || !self.pointer.native()
                || controller_ray_side(ev).is_some_and(|side| {
                    self.stick_focus.aimed_position(side).is_some()
                })
            {
                let has_pos = (0.0..=1.0).contains(&x)
                    && (0.0..=1.0).contains(&ev.normalized_y)
                    && (x != 0.0 || ev.normalized_y != 0.0);
                if has_pos {
                    self.aim(&ev.display_id, x, ev.normalized_y);
                } else if let Some((id, x, y)) = controller_ray_side(ev)
                    .and_then(|side| self.stick_focus.aimed_position(side))
                {
                    self.aim(&id, x, y);
                } else {
                    self.reaim_last_position();
                }
                self.joystick.note_native_scroll(Instant::now());
                self.emit_scroll_ticks(axis == REL_HWHEEL, motion_scroll_ticks(steps), false);
                self.sync();
            }
            return;
        }
        self.observe_stick_ray(ev, x, false);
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
                    self.native_seam.owner = controller_ray_side(ev)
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
    fn route_contact(&mut self, id: &str, action: i32, x: f32, y: f32) {
        if !self.native_touch(id, action, x, y) {
            self.pointer_press(id, action, x, y);
        }
    }

    fn pointer_press(&mut self, id: &str, action: i32, x: f32, y: f32) {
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
    fn restore_press_origin(&mut self) -> bool {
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
    fn click(&mut self, code: u16, now: Instant) {
        self.flush_click_release(None);
        if self.pointer_buttons & (1 << (code - BTN_LEFT)) != 0 {
            return;
        }
        self.emit(EV_KEY, code, 1);
        self.sync();
        self.click_release = Some((code, now + CLICK_HOLD));
    }

    /// Release a synthesized click's button if it is due at `now` (always with `None`).
    fn flush_click_release(&mut self, now: Option<Instant>) {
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

    fn finish_click_before_mouse_down(&mut self, code: u16) {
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
    fn press_begin(&mut self, now: Instant, x: f32, y: f32, id: &str) {
        // A second down without an up in between: keep whatever the host already sees.
        if self.press.is_some() {
            return;
        }
        self.press = Some((Press::Pending, now, x, y, id.to_owned()));
    }

    /// Resolve a pending press to a held left button once the pointer actually moves,
    /// i.e. the gesture turned out to be a click or a drag rather than a long press.
    fn commit_left(&mut self) {
        if self.press.as_ref().is_some_and(|(p, ..)| *p == Press::Pending) {
            self.emit(EV_KEY, BTN_LEFT, 1);
            if let Some((p, ..)) = self.press.as_mut() {
                *p = Press::LeftDown;
            }
        }
    }

    fn press_end(&mut self, now: Instant) {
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

    fn headset_key(&mut self, source: InputDeviceType, code: u16, down: bool) {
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

pub(crate) fn is_headset_keyboard(ev: &InputDeviceEvent) -> bool {
    matches!(InputDeviceType::try_from(ev.r#type),
        Ok(InputDeviceType::KInputDeviceKeyboardApple
            | InputDeviceType::KInputDeviceKeyboardWindows
            | InputDeviceType::KInputDeviceKeyboardUInput
            | InputDeviceType::KInputDeviceKeyboardAndroid))
}

pub(crate) fn is_input_reset(ev: &InputDeviceEvent) -> bool {
    ev.r#type == InputDeviceType::KInputDeviceNone as i32
        || (is_headset_keyboard(ev) && ev.keycode == -1 && !ev.down)
}

/// DesktopActivity selects PicoIME's Windows VK or Apple Carbon table from the
/// advertised OS. Neither is an Android keycode or a raw UInput scan code.
fn map_basic_keycode(dev_type: InputDeviceType, kc: i32) -> Option<u16> {
    match dev_type {
        InputDeviceType::KInputDeviceKeyboardAndroid => match kc {
            // AKEYCODE_0..9 (7..16) -> KEY_0..9
            7 => Some(11),
            8..=16 => Some((kc - 6) as u16),
            19 => Some(103), // Up
            20 => Some(108), // Down
            21 => Some(105), // Left
            22 => Some(106), // Right
            55 => Some(51),  // Comma
            56 => Some(52),  // Period
            57 => Some(56),  // Left Alt
            58 => Some(100), // Right Alt
            59 => Some(42),  // Left Shift
            60 => Some(54),  // Right Shift
            68 => Some(41),  // Grave
            69 => Some(12),  // Minus
            70 => Some(13),  // Equals
            71 => Some(26),  // Left bracket
            72 => Some(27),  // Right bracket
            73 => Some(43),  // Backslash
            74 => Some(39),  // Semicolon
            75 => Some(40),  // Apostrophe
            76 => Some(53),  // Slash
            92 => Some(104), // Page Up
            93 => Some(109), // Page Down
            112 => Some(111), // Forward Delete
            113 => Some(29), // Left Ctrl
            114 => Some(97), // Right Ctrl
            115 => Some(58), // Caps Lock
            116 => Some(70), // Scroll Lock
            117 => Some(125), // Left Meta
            118 => Some(126), // Right Meta
            120 => Some(99), // Print Screen
            121 => Some(119), // Pause
            122 => Some(102), // Home
            123 => Some(107), // End
            124 => Some(110), // Insert
            131..=140 => Some((kc - 72) as u16), // F1-F10
            141 => Some(87), // F11
            142 => Some(88), // F12
            143 => Some(69), // Num Lock
            144 => Some(82), // Numpad 0
            145..=147 => Some((kc - 66) as u16),
            148..=150 => Some((kc - 73) as u16),
            151..=153 => Some((kc - 80) as u16),
            154 => Some(98), // Numpad Divide
            155 => Some(55), // Numpad Multiply
            156 => Some(74), // Numpad Subtract
            157 => Some(78), // Numpad Add
            158 => Some(83), // Numpad Dot
            160 => Some(96), // Numpad Enter
            161 => Some(117), // Numpad Equals
            // AKEYCODE_ENTER=66, DEL=67, SPACE=62, ESC=111, TAB=61
            66 => Some(28),
            67 => Some(14),
            62 => Some(57),
            111 => Some(1),
            61 => Some(15),
            // AKEYCODE_A..Z (29..54)
            29 => Some(30),
            30 => Some(48),
            31 => Some(46),
            32 => Some(32),
            33 => Some(18),
            34 => Some(33),
            35 => Some(34),
            36 => Some(35),
            37 => Some(23),
            38 => Some(36),
            39 => Some(37),
            40 => Some(38),
            41 => Some(50),
            42 => Some(49),
            43 => Some(24),
            44 => Some(25),
            45 => Some(16),
            46 => Some(19),
            47 => Some(31),
            48 => Some(20),
            49 => Some(22),
            50 => Some(47),
            51 => Some(17),
            52 => Some(45),
            53 => Some(21),
            54 => Some(44),
            _ => None,
        },
        InputDeviceType::KInputDeviceKeyboardWindows => match kc {
            0x08 => Some(14),  // VK_BACK -> KEY_BACKSPACE
            0x09 => Some(15),  // VK_TAB -> KEY_TAB
            0x0D => Some(28),  // VK_ENTER -> KEY_ENTER
            0x13 => Some(119), // VK_PAUSE BREAK -> KEY_PAUSE
            0x14 => Some(58),  // VK_CAPS LOCK -> KEY_CAPSLOCK
            0x1B => Some(1),   // VK_ESC -> KEY_ESC
            0x20 => Some(57),  // VK_SPACE -> KEY_SPACE
            0x21 => Some(104), // VK_PAGE UP -> KEY_PAGEUP
            0x22 => Some(109), // VK_PAGE DOWN -> KEY_PAGEDOWN
            0x23 => Some(107), // VK_END -> KEY_END
            0x24 => Some(102), // VK_HOME -> KEY_HOME
            0x25 => Some(105), // VK_LEFT -> KEY_LEFT
            0x26 => Some(103), // VK_UP -> KEY_UP
            0x27 => Some(106), // VK_RIGHT -> KEY_RIGHT
            0x28 => Some(108), // VK_DOWN -> KEY_DOWN
            0x2C => Some(99),  // VK_PRT SCRN -> KEY_SYSRQ
            0x2D => Some(110), // VK_INSERT -> KEY_INSERT
            0x2E => Some(111), // VK_DELETE -> KEY_DELETE
            0x30 => Some(11),  // VK_NORMAL -> KEY_0
            0x31 => Some(2),   // VK_TRUE -> KEY_1
            0x32 => Some(3),   // VK_2 -> KEY_2
            0x33 => Some(4),   // VK_3 -> KEY_3
            0x34 => Some(5),   // VK_4 -> KEY_4
            0x35 => Some(6),   // VK_5 -> KEY_5
            0x36 => Some(7),   // VK_6 -> KEY_6
            0x37 => Some(8),   // VK_7 -> KEY_7
            0x38 => Some(9),   // VK_8 -> KEY_8
            0x39 => Some(10),  // VK_9 -> KEY_9
            0x41 => Some(30),  // VK_A -> KEY_A
            0x42 => Some(48),  // VK_B -> KEY_B
            0x43 => Some(46),  // VK_C -> KEY_C
            0x44 => Some(32),  // VK_D -> KEY_D
            0x45 => Some(18),  // VK_E -> KEY_E
            0x46 => Some(33),  // VK_F -> KEY_F
            0x47 => Some(34),  // VK_G -> KEY_G
            0x48 => Some(35),  // VK_H -> KEY_H
            0x49 => Some(23),  // VK_I -> KEY_I
            0x4A => Some(36),  // VK_J -> KEY_J
            0x4B => Some(37),  // VK_K -> KEY_K
            0x4C => Some(38),  // VK_L -> KEY_L
            0x4D => Some(50),  // VK_M -> KEY_M
            0x4E => Some(49),  // VK_N -> KEY_N
            0x4F => Some(24),  // VK_O -> KEY_O
            0x50 => Some(25),  // VK_P -> KEY_P
            0x51 => Some(16),  // VK_Q -> KEY_Q
            0x52 => Some(19),  // VK_R -> KEY_R
            0x53 => Some(31),  // VK_S -> KEY_S
            0x54 => Some(20),  // VK_T -> KEY_T
            0x55 => Some(22),  // VK_U -> KEY_U
            0x56 => Some(47),  // VK_V -> KEY_V
            0x57 => Some(17),  // VK_W -> KEY_W
            0x58 => Some(45),  // VK_X -> KEY_X
            0x59 => Some(21),  // VK_Y -> KEY_Y
            0x5A => Some(44),  // VK_Z -> KEY_Z
            0x5B => Some(125), // VK_L_WIN -> KEY_LEFTMETA
            0x5C => Some(126), // VK_R_WIN -> KEY_RIGHTMETA
            0x70 => Some(59),  // VK_F1 -> KEY_F1
            0x71 => Some(60),  // VK_F2 -> KEY_F2
            0x72 => Some(61),  // VK_F3 -> KEY_F3
            0x73 => Some(62),  // VK_F4 -> KEY_F4
            0x74 => Some(63),  // VK_F5 -> KEY_F5
            0x75 => Some(64),  // VK_F6 -> KEY_F6
            0x76 => Some(65),  // VK_F7 -> KEY_F7
            0x77 => Some(66),  // VK_F8 -> KEY_F8
            0x78 => Some(67),  // VK_F9 -> KEY_F9
            0x79 => Some(68),  // VK_F10 -> KEY_F10
            0x7A => Some(87),  // VK_F11 -> KEY_F11
            0x7B => Some(88),  // VK_F12 -> KEY_F12
            0x91 => Some(70),  // VK_SCROLL LOCK -> KEY_SCROLLLOCK
            0xA0 => Some(42),  // VK_L_SHIFT -> KEY_LEFTSHIFT
            0xA1 => Some(54),  // VK_R_SHIFT -> KEY_RIGHTSHIFT
            0xA2 => Some(29),  // VK_L_CTRL -> KEY_LEFTCTRL
            0xA3 => Some(97),  // VK_R_CTRL -> KEY_RIGHTCTRL
            0xA4 => Some(56),  // VK_L_ALT -> KEY_LEFTALT
            0xA5 => Some(100), // VK_R_ALT -> KEY_RIGHTALT
            0xBA => Some(39),  // VK_; -> KEY_SEMICOLON
            0xBB => Some(13),  // VK_= -> KEY_EQUAL
            0xBC => Some(51),  // VK_, -> KEY_COMMA
            0xBD => Some(12),  // VK_- -> KEY_MINUS
            0xBE => Some(52),  // VK_. -> KEY_DOT
            0xBF => Some(53),  // VK_/ -> KEY_SLASH
            0xC0 => Some(41),  // VK_` -> KEY_GRAVE
            0xDB => Some(26),  // VK_[ -> KEY_LEFTBRACE
            0xDC => Some(43),  // VK_\\ -> KEY_BACKSLASH
            0xDD => Some(27),  // VK_] -> KEY_RIGHTBRACE
            0xDE => Some(40),  // VK_OEM_7 (quote) -> KEY_APOSTROPHE
            _ => None,
        },
        InputDeviceType::KInputDeviceKeyboardApple => match kc {
            0x00 => Some(30),  // kVK_A -> KEY_A
            0x01 => Some(31),  // kVK_S -> KEY_S
            0x02 => Some(32),  // kVK_D -> KEY_D
            0x03 => Some(33),  // kVK_F -> KEY_F
            0x04 => Some(35),  // kVK_H -> KEY_H
            0x05 => Some(34),  // kVK_G -> KEY_G
            0x06 => Some(44),  // kVK_Z -> KEY_Z
            0x07 => Some(45),  // kVK_X -> KEY_X
            0x08 => Some(46),  // kVK_C -> KEY_C
            0x09 => Some(47),  // kVK_V -> KEY_V
            0x0B => Some(48),  // kVK_B -> KEY_B
            0x0C => Some(16),  // kVK_Q -> KEY_Q
            0x0D => Some(17),  // kVK_W -> KEY_W
            0x0E => Some(18),  // kVK_E -> KEY_E
            0x0F => Some(19),  // kVK_R -> KEY_R
            0x10 => Some(21),  // kVK_Y -> KEY_Y
            0x11 => Some(20),  // kVK_T -> KEY_T
            0x12 => Some(2),   // kVK_true -> KEY_1
            0x13 => Some(3),   // kVK_2 -> KEY_2
            0x14 => Some(4),   // kVK_3 -> KEY_3
            0x15 => Some(5),   // kVK_4 -> KEY_4
            0x16 => Some(7),   // kVK_6 -> KEY_6
            0x17 => Some(6),   // kVK_5 -> KEY_5
            0x18 => Some(13),  // kVK_= -> KEY_EQUAL
            0x19 => Some(10),  // kVK_9 -> KEY_9
            0x1A => Some(8),   // kVK_7 -> KEY_7
            0x1B => Some(12),  // kVK_- -> KEY_MINUS
            0x1C => Some(9),   // kVK_8 -> KEY_8
            0x1D => Some(11),  // kVK_normal -> KEY_0
            0x1E => Some(27),  // kVK_] -> KEY_RIGHTBRACE
            0x1F => Some(24),  // kVK_O -> KEY_O
            0x20 => Some(22),  // kVK_U -> KEY_U
            0x21 => Some(26),  // kVK_[ -> KEY_LEFTBRACE
            0x22 => Some(23),  // kVK_I -> KEY_I
            0x23 => Some(25),  // kVK_P -> KEY_P
            0x24 => Some(28),  // kVK_Enter -> KEY_ENTER
            0x25 => Some(38),  // kVK_L -> KEY_L
            0x26 => Some(36),  // kVK_J -> KEY_J
            0x27 => Some(40),  // kVK_‘ -> KEY_APOSTROPHE
            0x28 => Some(37),  // kVK_K -> KEY_K
            0x29 => Some(39),  // kVK_; -> KEY_SEMICOLON
            0x2A => Some(43),  // kVK_\\ -> KEY_BACKSLASH
            0x2B => Some(51),  // kVK_, -> KEY_COMMA
            0x2C => Some(53),  // kVK_/ -> KEY_SLASH
            0x2D => Some(49),  // kVK_N -> KEY_N
            0x2E => Some(50),  // kVK_M -> KEY_M
            0x2F => Some(52),  // kVK_. -> KEY_DOT
            0x30 => Some(15),  // kVK_Tab -> KEY_TAB
            0x31 => Some(57),  // kVK_Space -> KEY_SPACE
            0x32 => Some(41),  // kVK_` -> KEY_GRAVE
            0x33 => Some(111), // kVK_Delete -> KEY_DELETE
            0x35 => Some(1),   // kVK_Esc -> KEY_ESC
            0x36 => Some(126), // kVK_R_Command -> KEY_RIGHTMETA
            0x37 => Some(125), // kVK_L_Command -> KEY_LEFTMETA
            0x38 => Some(42),  // kVK_L_Shift -> KEY_LEFTSHIFT
            0x39 => Some(58),  // kVK_Caps Lock -> KEY_CAPSLOCK
            0x3A => Some(56),  // kVK_L_Option -> KEY_LEFTALT
            0x3B => Some(29),  // kVK_Control -> KEY_LEFTCTRL
            0x3C => Some(54),  // kVK_R_Shift -> KEY_RIGHTSHIFT
            0x3D => Some(100), // kVK_R_Option -> KEY_RIGHTALT
            0x60 => Some(63),  // kVK_F5 -> KEY_F5
            0x61 => Some(64),  // kVK_F6 -> KEY_F6
            0x62 => Some(65),  // kVK_F7 -> KEY_F7
            0x63 => Some(61),  // kVK_F3 -> KEY_F3
            0x64 => Some(66),  // kVK_F8 -> KEY_F8
            0x65 => Some(67),  // kVK_F9 -> KEY_F9
            0x67 => Some(87),  // kVK_F11 -> KEY_F11
            0x6D => Some(68),  // kVK_F10 -> KEY_F10
            0x6F => Some(88),  // kVK_F12 -> KEY_F12
            0x76 => Some(62),  // kVK_F4 -> KEY_F4
            0x78 => Some(60),  // kVK_F2 -> KEY_F2
            0x7A => Some(59),  // kVK_F1 -> KEY_F1
            0x7B => Some(105), // kVK_Left -> KEY_LEFT
            0x7C => Some(106), // kVK_Right -> KEY_RIGHT
            0x7D => Some(108), // kVK_Down -> KEY_DOWN
            0x7E => Some(103), // kVK_Up -> KEY_UP
            // kVK_Function (0x3F): KEY_FN (464) exceeds this uinput device's keybits.
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(type_: u16, code: u16, value: i32) -> InputEvent {
        InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_,
            code,
            value,
        }
    }

    #[test]
    fn one_report_is_serialized_as_one_contiguous_write() {
        let events = [event(EV_KEY, BTN_LEFT, 1), event(EV_SYN, SYN_REPORT, 0)];
        let bytes = encode_report(&events);
        assert_eq!(bytes.len(), std::mem::size_of::<InputEvent>() * 2);
        let second = &bytes[std::mem::size_of::<InputEvent>()..];
        assert_eq!(&second[16..18], &EV_SYN.to_ne_bytes());
        assert_eq!(&second[18..20], &SYN_REPORT.to_ne_bytes());
    }
}

#[cfg(test)]
#[test]
fn native_touch_undoes_output_rotation() {
    assert_eq!(panel_position("90", 0., 0.), Some((0., 1.)));
    assert_eq!(panel_position("180", 1., 0.), Some((0., 1.)));
    assert_eq!(panel_position("Flipped270", 1., 0.), Some((1., 0.)));
    assert_eq!(panel_position("Normal", f32::NAN, 0.), None);
}

#[cfg(test)]
#[test]
#[ignore = "requires write access to /dev/uinput; creates a virtual touchscreen but sends no taps"]
fn live_touchscreen_opens() {
    let _touch = Touchscreen::open().unwrap();
    assert!(
        std::fs::read_to_string("/proc/bus/input/devices")
            .unwrap()
            .contains("PICO Connect Touchscreen")
    );
}

#[cfg(test)]
#[test]
fn desktop_scroll_accepts_axis_only_motion() {
    assert_eq!(scroll_motion(8, 0, -1), Some((REL_WHEEL, -1)));
    assert_eq!(scroll_motion(7, 10, 1), Some((REL_HWHEEL, 1)));
    assert_eq!(scroll_motion(2, 9, 3), Some((REL_WHEEL, 3)));
    assert_eq!(scroll_motion(2, 0, 3), None);
    assert_eq!(scroll_motion(8, 9, 0), None);
}

#[cfg(test)]
#[test]
fn motion_scroll_normalizes_wheel_delta_and_detents() {
    assert_eq!(motion_scroll_ticks(-1), -1.0);
    assert_eq!(motion_scroll_ticks(3), 3.0);
    assert_eq!(motion_scroll_ticks(120), 1.0);
    assert_eq!(motion_scroll_ticks(-120), -1.0);
    assert!((motion_scroll_ticks(60) - 0.5).abs() < 1e-6);
}

#[cfg(test)]
#[test]
fn joystick_scroll_velocity_respects_deadzone_dominance_speed_and_invert() {
    // Inside deadzone -> zero
    assert_eq!(
        joystick_scroll_velocity(0.15, -0.19, 1.0, false),
        (0.0, 0.0)
    );
    // Strong vertical push suppresses minor horizontal wobble
    let (vx, vy) = joystick_scroll_velocity(0.25, 1.0, 1.0, false);
    assert_eq!(vx, 0.0);
    assert!((vy - 18.0).abs() < 1e-6);
    // Inverted vertical + 2x speed
    let (vx_inv, vy_inv) = joystick_scroll_velocity(0.0, 1.0, 2.0, true);
    assert_eq!(vx_inv, 0.0);
    assert!((vy_inv + 36.0).abs() < 1e-6);
    // Strong diagonal preserves both axes
    let (dx, dy) = joystick_scroll_velocity(0.6, -0.6, 1.0, false);
    assert!(dx > 0.0 && dy < 0.0);
}

#[cfg(test)]
#[test]
fn joystick_scroller_respects_native_suppression_and_staleness() {
    let mut scroller = JoystickScroller {
        enabled: true,
        profiles: std::array::from_fn(|_| StickProfile { scroll_acceleration: JOYSTICK_ACCEL_MAX_DEFAULT, invert_scroll_y: false, ..Default::default() }),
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
    };
    let t0 = Instant::now();
    scroller.update_hand(SideType::KSideRight, true, 0.0, -0.8, t0);
    assert!(scroller.is_active_at(t0));
    let (_, vy) = scroller.pick_velocity(t0);
    assert!(vy < 0.0);

    // Native scroll suppresses joystick scrolling for 500ms
    scroller.note_native_scroll(t0);
    assert_eq!(
        scroller.pick_velocity(t0 + Duration::from_millis(100)),
        (0.0, 0.0)
    );
    assert!((scroller.pick_velocity(t0 + Duration::from_millis(600))).1 == 0.0); // > 300ms stale too!

    // Fresh update after native suppression expires resumes
    let t1 = t0 + Duration::from_millis(600);
    scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t1);
    assert!(scroller.pick_velocity(t1).1 > 0.0);
    assert_eq!(
        scroller.pick_velocity(t1 + Duration::from_millis(350)),
        (0.0, 0.0)
    );
}

#[cfg(test)]
#[test]
fn joystick_accel_multiplier_ramps_smoothly_and_respects_gentle_tilt() {
    // Initial precision window stays at 1.0x
    assert_eq!(joystick_accel_multiplier(0.0, 1.0, 5.0), 1.0);
    assert_eq!(
        joystick_accel_multiplier(JOYSTICK_ACCEL_DELAY_SECS, 1.0, 5.0),
        1.0
    );
    // Gentle tilt stays at 1.0x even after holding for a long time
    assert_eq!(joystick_accel_multiplier(5.0, 0.25, 5.0), 1.0);
    // Disabled acceleration (accel_max = 1.0) stays at 1.0x
    assert_eq!(joystick_accel_multiplier(5.0, 1.0, 1.0), 1.0);
    // Midpoint of ramp at full deflection -> 3.0x
    let mid_t = JOYSTICK_ACCEL_DELAY_SECS + JOYSTICK_ACCEL_RAMP_SECS * 0.5;
    assert!((joystick_accel_multiplier(mid_t, 1.0, 5.0) - 3.0).abs() < 1e-6);
    // Full ramp -> 5.0x
    let full_t = JOYSTICK_ACCEL_DELAY_SECS + JOYSTICK_ACCEL_RAMP_SECS;
    assert!((joystick_accel_multiplier(full_t, 1.0, 5.0) - 5.0).abs() < 1e-6);
    assert!((joystick_accel_multiplier(full_t + 2.0, 1.0, 5.0) - 5.0).abs() < 1e-6);
}

#[cfg(test)]
#[test]
fn joystick_scroller_accelerates_on_hold_and_resets_on_reversal_or_release() {
    let mut scroller = JoystickScroller {
        enabled: true,
        profiles: std::array::from_fn(|_| StickProfile { scroll_acceleration: 5.0, invert_scroll_y: false, ..Default::default() }),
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
    };
    let t0 = Instant::now();
    scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t0);
    let (_, v0) = scroller.tick_velocity(t0);
    assert!((v0 - 18.0).abs() < 1e-6);

    // Keep feeding fresh stick updates while holding down for 1.5s -> ramps to 5x (90 ticks/s)
    let mut t = t0;
    for _ in 0..6 {
        t += Duration::from_millis(250);
        scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t);
        scroller.tick_velocity(t);
    }
    let (_, v_held) = scroller.tick_velocity(t);
    assert!((v_held - 90.0).abs() < 1e-6);

    // Reversing direction immediately resets acceleration back to 1.0x
    let t_rev = t + Duration::from_millis(16);
    scroller.update_hand(SideType::KSideRight, true, 0.0, -1.0, t_rev);
    let (_, v_rev) = scroller.tick_velocity(t_rev);
    assert!((v_rev + 18.0).abs() < 1e-6);

    // Ramp up again, then switch to horizontal axis -> resets back to 1.0x
    let mut t2 = t_rev;
    for _ in 0..6 {
        t2 += Duration::from_millis(250);
        scroller.update_hand(SideType::KSideRight, true, 0.0, -1.0, t2);
        scroller.tick_velocity(t2);
    }
    assert!((scroller.tick_velocity(t2).1 + 90.0).abs() < 1e-6);

    let t_horiz = t2 + Duration::from_millis(16);
    scroller.update_hand(SideType::KSideRight, true, 1.0, 0.0, t_horiz);
    let (vx_horiz, vy_horiz) = scroller.tick_velocity(t_horiz);
    assert!((vx_horiz - 18.0).abs() < 1e-6);
    assert_eq!(vy_horiz, 0.0);

    // Release stick -> resets accel so next push starts at 1.0x
    let t_rel = t_horiz + Duration::from_millis(16);
    scroller.update_hand(SideType::KSideRight, false, 0.0, 0.0, t_rel);
    assert_eq!(scroller.tick_velocity(t_rel), (0.0, 0.0));
    assert!(scroller.accel_started.is_none());
}

#[cfg(test)]
#[test]
fn input_device_wheel_keycode_101_does_not_click_left_button() {
    use crate::proto::ps_rpc::Vector;
    let mut dev = VirtualInputDevice {
        file: None,
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        pending: Vec::new(),
    };
    let ev = InputDeviceEvent {
        r#type: InputDeviceType::KInputDeviceMouse as i32,
        keycode: 101,
        down: true,
        relative: Some(Vector {
            x: 0.0,
            y: -2.0,
            z: 0.0,
        }),
        absolute: None,
    };
    dev.handle_input_device(&ev);
    assert!(dev.joystick.last_native_scroll.is_some());
    assert!(
        !dev.pending
            .iter()
            .any(|e| e.type_ == EV_KEY && e.code == BTN_LEFT)
    );
}

#[cfg(test)]
/// Decode raw `input_event` bytes written to a uinput file into `(type, code, value)`.
pub(crate) fn decode_reports(buf: &[u8]) -> impl Iterator<Item = (u16, u16, i32)> + '_ {
    const SZ: usize = std::mem::size_of::<InputEvent>();
    let (chunks, _rest) = buf.as_chunks::<SZ>();
    chunks.iter().map(|c| {
        let e = unsafe { std::ptr::read_unaligned(c.as_ptr().cast::<InputEvent>()) };
        (e.type_, e.code, e.value)
    })
}

#[cfg(test)]
/// Substitute a socket for uinput so session tests never type on the real desktop.
pub(crate) fn emulated_input() -> (VirtualInputDevice, std::os::unix::net::UnixStream) {
    let (tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let dev = VirtualInputDevice {
        file: Some(File::from(std::os::fd::OwnedFd::from(tx))),
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        pending: Vec::new(),
    };
    (dev, rx)
}

#[cfg(test)]
/// Return the evdev reports as `(type, code, value)` triples, grouped by SYN_REPORT.
fn emulate_events(events: &[InputDeviceEvent]) -> Vec<Vec<(u16, u16, i32)>> {
    use std::io::Read;

    let (mut dev, mut rx) = emulated_input();
    for ev in events {
        dev.handle_input_device(ev);
    }
    // Dropping the device closes the writer so `read_to_end` terminates.
    drop(dev);
    let mut buf = Vec::new();
    rx.read_to_end(&mut buf).unwrap();
    let events: Vec<(u16, u16, i32)> = decode_reports(&buf).collect();
    let mut reports = Vec::new();
    let mut current = Vec::new();
    for e in events {
        current.push(e);
        if e.0 == EV_SYN {
            reports.push(std::mem::take(&mut current));
        }
    }
    reports
}

#[cfg(test)]
fn key_event(kind: InputDeviceType, keycode: i32, down: bool) -> InputDeviceEvent {
    InputDeviceEvent {
        r#type: kind as i32,
        keycode,
        down,
        relative: None,
        absolute: None,
    }
}

#[cfg(test)]
#[test]
fn headset_windows_keyboard_keys_are_fully_translated() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    // Spot-check the keycodes PicoIME emits for keys that were previously dropped.
    let cases = [
        (0x41, 30, "A"),
        (0x5A, 44, "Z"),
        (0x30, 11, "0"),
        (0x39, 10, "9"),
        (0x70, 59, "F1"),
        (0x7B, 88, "F12"),
        (0xA0, 42, "Left Shift"),
        (0xA3, 97, "Right Ctrl"),
        (0xA5, 100, "Right Alt"),
        (0x5B, 125, "Left Win"),
        (0x2E, 111, "Delete"),
        (0x2D, 110, "Insert"),
        (0x21, 104, "Page Up"),
        (0x23, 107, "End"),
        (0x2C, 99, "Print Screen"),
        (0xBD, 12, "Minus"),
        (0xC0, 41, "Grave"),
        (0xDB, 26, "Left Bracket"),
        (0xDC, 43, "Backslash"),
        (0xDE, 40, "Quote"),
    ];
    for (kc, key, name) in cases {
        assert_eq!(
            map_basic_keycode(T::KInputDeviceKeyboardWindows, kc),
            Some(key),
            "Windows VK {kc:#x} ({name})"
        );
    }
}

#[cfg(test)]
#[test]
fn headset_apple_keyboard_keys_are_fully_translated() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    let cases = [
        (0x00, 30, "A"),
        (0x0C, 16, "Q"),
        (0x12, 2, "1"),
        (0x1D, 11, "0"),
        (0x24, 28, "Return"),
        (0x33, 111, "Forward Delete"),
        (0x35, 1, "Escape"),
        (0x7A, 59, "F1"),
        (0x6F, 88, "F12"),
        (0x38, 42, "Left Shift"),
        (0x3B, 29, "Control"),
        (0x3A, 56, "Left Option"),
        (0x3D, 100, "Right Option"),
        (0x37, 125, "Left Command"),
        (0x7B, 105, "Left Arrow"),
        (0x7E, 103, "Up Arrow"),
    ];
    for (kc, key, name) in cases {
        assert_eq!(
            map_basic_keycode(T::KInputDeviceKeyboardApple, kc),
            Some(key),
            "macOS kVK {kc:#x} ({name})"
        );
    }
    // Fn has no evdev code within this uinput device's keybits and must be ignored.
    assert_eq!(map_basic_keycode(T::KInputDeviceKeyboardApple, 0x3F), None);
}

#[cfg(test)]
#[test]
fn every_key_the_headset_ime_can_send_maps_to_a_registered_uinput_key() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    // Headset keyboard translations stay in the basic range; extended keys are controller-only.
    for kind in [T::KInputDeviceKeyboardWindows, T::KInputDeviceKeyboardApple] {
        for kc in 0..256 {
            if let Some(key) = map_basic_keycode(kind, kc) {
                assert!(
                    (1..=248).contains(&key),
                    "{kind:?} keycode {kc:#x} -> {key} is outside the uinput keybit range"
                );
            }
        }
    }
}

#[cfg(test)]
#[test]
fn keyboard_event_is_emitted_as_evdev_key_press_and_release() {
    use crate::proto::ps_rpc::pico_connect::InputDeviceType as T;
    // Windows VK_A (0x41) -> KEY_A (30), macOS kVK_ANSI_Return (0x24) -> KEY_ENTER (28).
    let reports = emulate_events(&[
        key_event(T::KInputDeviceKeyboardWindows, 0x41, true),
        key_event(T::KInputDeviceKeyboardWindows, 0x41, false),
        key_event(T::KInputDeviceKeyboardApple, 0x24, true),
    ]);
    assert_eq!(
        reports,
        vec![
            vec![(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 0), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 28, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 28, 0), (EV_SYN, SYN_REPORT, 0)],
        ]
    );
}

/// Drive `MotionEvent`s (down=0, move=2, up=1) through a device with a single mapped
/// display and return the evdev button reports it wrote as `(code, value)`.
#[cfg(test)]
fn emulate_taps(steps: &[(Duration, i32, f32, f32)]) -> Vec<Vec<(u16, i32)>> {
    emulate_frames(steps)
        .into_iter()
        .map(|f| {
            f.into_iter()
                .filter(|e| e.0 == EV_KEY)
                .map(|e| (e.1, e.2))
                .collect::<Vec<_>>()
        })
        .filter(|r: &Vec<_>| !r.is_empty())
        .collect()
}

/// Feed `steps` (time, action, x, y) as MotionEvents and return every uinput frame
/// (type, code, value) written, including the delayed release of a click.
#[cfg(test)]
fn emulate_frames(steps: &[(Duration, i32, f32, f32)]) -> Vec<Vec<(u16, u16, i32)>> {
    use crate::proto::ps_rpc::pico_connect::DisplayType;
    use std::os::fd::{FromRawFd, IntoRawFd};

    let t0 = Instant::now();
    TEST_NOW.with(|c| c.set(t0));
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut dev = VirtualInputDevice {
        file: Some(unsafe { File::from_raw_fd(tx.into_raw_fd()) }),
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::from([("1".to_string(), "DP-1".to_string())]),
        rects: HashMap::from([(
            "DP-1".to_string(),
            LogicalMonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )]),
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        bounds: LayoutBounds::from_rects(&HashMap::from([(
            "DP-1".to_string(),
            LogicalMonitorRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
        )])),
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        pending: Vec::new(),
    };
    dev.set_layout(&[DisplayInfo {
        display_id: "1".to_string(),
        display_type: DisplayType::KDisplayTypePhysical as i32,
        display_name: "DP-1".to_string(),
        current_resolution: Some(crate::proto::ps_rpc::pico_connect::Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        }),
        ..Default::default()
    }]);
    for (at, action, x, y) in steps {
        TEST_NOW.with(|c| c.set(t0 + *at));
        dev.handle_motion(&MotionEvent {
            display_id: "1".to_string(),
            action_event: *action,
            normalized_x: *x,
            normalized_y: *y,
            ..Default::default()
        });
    }
    // The session tick releases a synthesized click's button once it has been held.
    let last = steps.last().map_or(Duration::ZERO, |s| s.0);
    TEST_NOW.with(|c| c.set(t0 + last + CLICK_HOLD));
    dev.tick_click_release();
    drop(dev);
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut rx, &mut buf).unwrap();
    let mut reports = Vec::new();
    let mut current = Vec::new();
    for (type_, code, value) in decode_reports(&buf) {
        if type_ == EV_SYN {
            reports.push(std::mem::take(&mut current));
        } else {
            current.push((type_, code, value));
        }
    }
    reports.into_iter().filter(|r| !r.is_empty()).collect()
}

#[cfg(test)]
#[test]
fn quick_tap_is_a_left_click() {
    // Down then up 50ms later: left press and release, never the right button.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(50), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_LEFT, 1)], vec![(BTN_LEFT, 0)]]);
}

#[cfg(test)]
#[test]
fn long_press_then_release_is_a_right_click() {
    // Held still for 600ms (>= 450ms threshold) without moving, then released.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(600), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_RIGHT, 1)], vec![(BTN_RIGHT, 0)]]);
    assert!(
        !r.iter().flatten().any(|(c, _)| *c == BTN_LEFT),
        "a long press must not also click the left button"
    );
}

#[cfg(test)]
#[test]
fn press_that_moves_becomes_a_left_drag_not_a_right_click() {
    // Held long, but dragged beyond the slop distance: it is a drag, so left button.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(100), 2, 0.6, 0.5),
        (Duration::from_millis(700), 1, 0.6, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_LEFT, 1)], vec![(BTN_LEFT, 0)]]);
}

#[cfg(test)]
#[test]
fn stationary_move_events_do_not_turn_a_press_into_a_drag() {
    // Tiny in-place jitter (well inside the slop distance) must not be treated as a drag:
    // the press stays pending and is still delivered as one clean click.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(100), 2, 0.501, 0.5),
        (Duration::from_millis(200), 2, 0.5, 0.501),
        (Duration::from_millis(260), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_LEFT, 1)], vec![(BTN_LEFT, 0)]]);
}

#[cfg(test)]
#[test]
fn stationary_long_press_with_jitter_is_still_a_right_click() {
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(200), 2, 0.503, 0.5),
        (Duration::from_millis(400), 2, 0.5, 0.504),
        (Duration::from_millis(600), 1, 0.5, 0.5),
    ]);
    assert_eq!(r, vec![vec![(BTN_RIGHT, 1)], vec![(BTN_RIGHT, 0)]]);
}

#[cfg(test)]
#[test]
fn cancelling_a_press_does_not_click() {
    // ACTION_CANCEL (3) discards the press. The host only ever sees button *releases*
    // (the existing safety behaviour of `release_buttons`), never a press.
    let r = emulate_taps(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(600), 3, 0.5, 0.5),
    ]);
    let pressed: Vec<_> = r.iter().flatten().filter(|(_, v)| *v == 1).collect();
    assert!(pressed.is_empty(), "cancel must not press a button: {r:?}");
}

#[cfg(test)]
#[test]
fn kde_uinput_path_carries_pointer_and_keyboard_together() {
    use crate::proto::ps_rpc::pico_connect::{DisplayType, Resolution};
    use std::os::fd::{FromRawFd, IntoRawFd};

    // KDE / X11: no Wayland virtual pointer, so mouse *and* keyboard share one uinput device.
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut dev = VirtualInputDevice {
        file: Some(unsafe { File::from_raw_fd(tx.into_raw_fd()) }),
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        cursor_policy: Some(CursorPolicy::Always),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        pending: Vec::new(),
    };
    dev.set_layout(&[DisplayInfo {
        display_id: "1".to_string(),
        display_type: DisplayType::KDisplayTypePhysical as i32,
        display_name: "DP-1".to_string(),
        current_resolution: Some(Resolution {
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
        }),
        ..Default::default()
    }]);
    // Hover with an unknown display id must still move the pointer (unmapped uinput aim).
    dev.handle_motion(&MotionEvent {
        display_id: String::new(),
        action_event: 7,
        normalized_x: 0.25,
        normalized_y: 0.75,
        ..Default::default()
    });
    // A keyboard key must reach the same device.
    dev.handle_input_device(&key_event(
        InputDeviceType::KInputDeviceKeyboardWindows,
        0x41,
        true,
    ));
    drop(dev);
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut rx, &mut buf).unwrap();
    let evs: Vec<(u16, u16, i32)> = decode_reports(&buf).collect();
    assert!(
        evs.contains(&(EV_ABS, ABS_X, (0.25 * ABS_MAX as f32) as i32)),
        "pointer must move over uinput on KDE: {evs:?}"
    );
    assert!(
        evs.contains(&(EV_ABS, ABS_Y, (0.75 * ABS_MAX as f32) as i32)),
        "pointer must move over uinput on KDE: {evs:?}"
    );
    assert!(
        evs.contains(&(EV_KEY, 30, 1)),
        "keyboard must reach the same uinput device on KDE: {evs:?}"
    );
}

#[cfg(test)]
#[test]
fn legacy_joystick_axes_map_up_down_left_right() {
    // Non-legacy stays identity
    assert_eq!(map_joystick_axes(0.5, -0.25, false), (0.5, -0.25));

    // Legacy 10.6.6 (PICO 4 Ultra):
    // Up (jx=-1, jy=0) -> scroll UP (vx=0, vy=+18)
    let (hx, vy) = map_joystick_axes(-1.0, 0.0, true);
    assert_eq!((hx, vy), (0.0, 1.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert_eq!(svx, 0.0);
    assert!((svy - 18.0).abs() < 1e-6);

    // Down (jx=+1, jy=0) -> scroll DOWN (vx=0, vy=-18)
    let (hx, vy) = map_joystick_axes(1.0, 0.0, true);
    assert_eq!((hx, vy), (0.0, -1.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert_eq!(svx, 0.0);
    assert!((svy + 18.0).abs() < 1e-6);

    // Left (jx=0, jy=+1) -> scroll LEFT (vx=-18, vy=0)
    let (hx, vy) = map_joystick_axes(0.0, 1.0, true);
    assert_eq!((hx, vy), (-1.0, 0.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert!((svx + 18.0).abs() < 1e-6);
    assert_eq!(svy, 0.0);

    // Right (jx=0, jy=-1) -> scroll RIGHT (vx=+18, vy=0)
    let (hx, vy) = map_joystick_axes(0.0, -1.0, true);
    assert_eq!((hx, vy), (1.0, 0.0));
    let (svx, svy) = joystick_scroll_velocity(hx, vy, 1.0, false);
    assert!((svx - 18.0).abs() < 1e-6);
    assert_eq!(svy, 0.0);
}

#[cfg(test)]
#[test]
fn joystick_scroll_invert_defaults_to_true() {
    assert!(parse_joystick_invert(None));
    assert!(parse_joystick_invert(Some("1")));
    assert!(!parse_joystick_invert(Some("0")));
}

#[cfg(test)]
#[test]
fn kde_virtual_display_and_unmapped_uinput_aim_succeed() {
    use crate::proto::ps_rpc::pico_connect::{DisplayType, Resolution};

    let mut rects = HashMap::from([(
        "DP-1".to_string(),
        LogicalMonitorRect {
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        },
    )]);
    let displays = vec![
        DisplayInfo {
            display_id: "1".to_string(),
            display_type: DisplayType::KDisplayTypePhysical as i32,
            display_name: "DP-1".to_string(),
            origin_x: 100.0,
            origin_y: 100.0,
            current_resolution: Some(Resolution {
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
            }),
            ..Default::default()
        },
        DisplayInfo {
            display_id: "2".to_string(),
            display_type: DisplayType::KDisplayTypePicoVirtual as i32,
            display_name: "PICO Virtual (PW#42)".to_string(),
            origin_x: 2560.0,
            origin_y: 0.0,
            current_resolution: Some(Resolution {
                width: 1920.0,
                height: 1080.0,
                scale: 1.0,
            }),
            ..Default::default()
        },
    ];
    fill_missing_display_rects(&mut rects, &displays);
    assert_eq!(rects["DP-1"].x, 0);
    assert_eq!(rects["DP-1"].width, 2560);
    assert_eq!(rects["PICO Virtual (PW#42)"].x, 2560);
    assert_eq!(rects["PICO Virtual (PW#42)"].width, 1920);
    let bounds = LayoutBounds::from_rects(&rects);
    assert_eq!(
        point_with_bounds(&rects, bounds, "PICO Virtual (PW#42)", 0.5, 0.5),
        Some((2560 + 960, 540, 4480, 1440))
    );

    let mut uinput_dev = VirtualInputDevice {
        file: None,
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects,
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        bounds,
        cursor_policy: Some(CursorPolicy::Always),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        pending: Vec::new(),
    };
    assert!(uinput_dev.aim("", 0.5, 0.5));
    assert!(uinput_dev.aim("unknown", 0.25, 0.75));
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
enum PointerOp {
    Absolute(u32, u32, u32, u32),
    Scroll { horizontal: bool, continuous: bool },
}

#[cfg(test)]
struct RecordingPointer(std::sync::Arc<std::sync::Mutex<Vec<PointerOp>>>);

#[cfg(test)]
impl PointerBackend for RecordingPointer {
    fn native(&self) -> bool {
        true
    }
    fn absolute_norm(&mut self, _batch: &mut Vec<InputEvent>, _x: f32, _y: f32) {}
    fn absolute(&mut self, _batch: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
        self.0
            .lock()
            .unwrap()
            .push(PointerOp::Absolute(x, y, w, h));
    }
    fn relative(&mut self, _batch: &mut Vec<InputEvent>, _dx: f64, _dy: f64) {}
    fn button(&mut self, _batch: &mut Vec<InputEvent>, _code: u16, _down: bool) {}
    fn scroll(
        &mut self,
        _batch: &mut Vec<InputEvent>,
        horizontal: bool,
        _ticks: f64,
        continuous: bool,
    ) {
        self.0.lock().unwrap().push(PointerOp::Scroll {
            horizontal,
            continuous,
        });
    }
}

#[cfg(test)]
fn niri_test_device() -> (
    VirtualInputDevice,
    std::sync::Arc<std::sync::Mutex<Vec<PointerOp>>>,
) {
    let ops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let rects = HashMap::from([
        (
            "DP-1".to_string(),
            LogicalMonitorRect {
                x: 0,
                y: 0,
                width: 1200,
                height: 1920,
            },
        ),
        (
            "HDMI-A-1".to_string(),
            LogicalMonitorRect {
                x: 1200,
                y: 0,
                width: 1706,
                height: 1066,
            },
        ),
    ]);
    let bounds = LayoutBounds::from_rects(&rects);
    let dev = VirtualInputDevice {
        file: None,
        pointer: Box::new(RecordingPointer(ops.clone())),
        outputs: HashMap::from([
            ("1".to_string(), "DP-1".to_string()),
            ("2".to_string(), "HDMI-A-1".to_string()),
        ]),
        rects,
        bounds,
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller {
            enabled: true,
            profiles: std::array::from_fn(|_| StickProfile { scroll_acceleration: JOYSTICK_ACCEL_MAX_DEFAULT, invert_scroll_y: false, ..Default::default() }),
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
        },
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        pending: Vec::new(),
    };
    (dev, ops)
}

#[cfg(test)]
#[test]
fn cursor_policy_controls_all_ray_hover_formats_and_preserves_the_last_valid_aim() {
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};
    let (mut dev, ops) = niri_test_device();
    dev.set_display_stream_x_scale("1", 1200, 16);
    let hover = MotionEvent {
        display_id: "1".into(),
        action_event: 9,
        normalized_x: 600.0 / 1216.0,
        normalized_y: 0.25,
        ..Default::default()
    };
    let multi = MultiMotionEvent {
        display_id: "2".into(),
        action_masked: 7,
        pointer_count: 1,
        pointers: vec![MultiMotionPointer {
            x_norm: 0.2,
            y_norm: 0.3,
            ..Default::default()
        }],
        ..Default::default()
    };
    let touch = MultipleTouchEvent {
        display_id: "1".into(),
        events: vec![TouchEvent {
            event_type: TouchEventType::KTouchEventTypeHover as i32,
            pos_x: 600.0 / 1216.0,
            pos_y: 0.6,
            ..Default::default()
        }],
    };
    for (policy, moves) in [(CursorPolicy::Always, 3), (CursorPolicy::OnInput, 0)] {
        dev.set_cursor_policy(policy);
        dev.handle_motion(&hover);
        dev.handle_multi_motion(&multi);
        dev.handle_touch(&touch);
        dev.handle_motion(&MotionEvent { normalized_x: -1.0, ..hover.clone() });
        dev.handle_motion(&MotionEvent { normalized_y: f32::NAN, ..hover.clone() });
        assert_eq!(ops.lock().unwrap().len(), moves);
        assert_eq!(dev.last_aim, Some(("1".into(), 0.5, 0.6)));
        ops.lock().unwrap().clear();
    }

    // A coordinate-free mapped button starts at the most recent aim. While held,
    // the ray is a drag; on release a passive ray must stop taking the cursor.
    let mut button = ControllerButtonEvent {
        active: true,
        hand_side: SideType::KSideLeft as i32,
        state: CONTROLLER_BUTTON_MASKS[0],
        ..Default::default()
    };
    dev.handle_controller_button(&button, false);
    dev.handle_multi_motion(&multi);
    button.state = 0;
    dev.handle_controller_button(&button, false);
    dev.handle_motion(&hover);
    let op = |name, x, y| {
        let (x, y, w, h) = point_with_bounds(&dev.rects, dev.bounds, name, x, y).unwrap();
        PointerOp::Absolute(x, y, w, h)
    };
    assert_eq!(ops.lock().unwrap().as_slice(), &[op("DP-1", 0.5, 0.6), op("HDMI-A-1", 0.2, 0.3)]);
}

#[cfg(test)]
#[test]
fn cursor_policy_preserves_backend_defaults_and_explicit_choice_across_touch_changes() {
    let (mut dev, _) = niri_test_device();
    assert_eq!(dev.cursor_policy(), CursorPolicy::OnInput);
    dev.pointer = Box::new(UinputPointer::default());
    dev.cursor_policy = None;
    assert_eq!(dev.cursor_policy(), CursorPolicy::Always);
    dev.kde_touch = Some(HashMap::new());
    assert_eq!(dev.cursor_policy(), CursorPolicy::OnInput);
    dev.set_cursor_policy(CursorPolicy::Always);
    assert_eq!(dev.cursor_policy(), CursorPolicy::Always);
    dev.set_cursor_policy(CursorPolicy::OnInput);
    dev.set_touch_mode(false);
    assert_eq!(dev.cursor_policy(), CursorPolicy::OnInput);
}

#[cfg(test)]
#[test]
fn joystick_scroll_tracks_latest_hover_after_click_and_while_scrolling() {
    let (mut dev, ops) = niri_test_device();

    // 1. Click on display "1" (0.2, 0.2) -> sets last_aim via aim().
    for action in [0, 1] {
        dev.handle_motion(&MotionEvent {
            display_id: "1".to_string(),
            action_event: action,
            normalized_x: 0.2,
            normalized_y: 0.2,
            ..Default::default()
        });
    }
    let click_aim = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.2, 0.2).unwrap();
    assert!(ops.lock().unwrap().iter().any(|op| {
        *op == PointerOp::Absolute(click_aim.0, click_aim.1, click_aim.2, click_aim.3)
    }));
    ops.lock().unwrap().clear();

    // 2. Hover on display "2" (0.5, 0.5) with OnInput -> zero pointer moves emitted.
    for action in [9, 7] {
        dev.handle_motion(&MotionEvent {
            display_id: "2".to_string(),
            action_event: action,
            normalized_x: 0.5,
            normalized_y: 0.5,
            ..Default::default()
        });
    }
    assert!(
        ops.lock().unwrap().is_empty(),
        "OnInput must not move the cursor on hover alone"
    );

    // 3. Deflect thumbstick and tick -> cursor moves to display "2" (0.5, 0.5) and scrolls.
    dev.handle_controller_button(
        &ControllerButtonEvent {
            hand_side: SideType::KSideRight as i32,
            active: true,
            joystick_y: -0.8,
            ..Default::default()
        },
        false,
    );
    dev.tick_joystick_scroll();
    let aim_d2_a = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.5, 0.5).unwrap();
    {
        let log = ops.lock().unwrap();
        assert_eq!(
            log[0],
            PointerOp::Absolute(aim_d2_a.0, aim_d2_a.1, aim_d2_a.2, aim_d2_a.3)
        );
        assert!(log.iter().any(|op| matches!(
            op,
            PointerOp::Scroll {
                horizontal: false,
                continuous: true
            }
        )));
    }
    ops.lock().unwrap().clear();

    // 4. Move hover while scrolling -> subsequent ticks follow the new ray positions across displays.
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 7,
        normalized_x: 0.8,
        normalized_y: 0.3,
        ..Default::default()
    });
    assert!(ops.lock().unwrap().is_empty());
    dev.tick_joystick_scroll();
    let aim_d2_b = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.8, 0.3).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(aim_d2_b.0, aim_d2_b.1, aim_d2_b.2, aim_d2_b.3)
    );
    ops.lock().unwrap().clear();

    dev.handle_motion(&MotionEvent {
        display_id: "1".to_string(),
        action_event: 7,
        normalized_x: 0.6,
        normalized_y: 0.7,
        ..Default::default()
    });
    dev.tick_joystick_scroll();
    let aim_d1 = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.6, 0.7).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(aim_d1.0, aim_d1.1, aim_d1.2, aim_d1.3)
    );
}

#[cfg(test)]
#[test]
fn niri_cross_output_drag_commits_even_at_same_normalized_point() {
    let (mut dev, ops) = niri_test_device();
    let event = |id: &str, action_event| MotionEvent {
        display_id: id.into(), action_event, normalized_x: 0.5,
        normalized_y: 0.5, ..Default::default()
    };
    let destination = dev.mapped_aim("2", 0.5, 0.5).unwrap();
    dev.handle_motion(&event("1", 0));
    dev.handle_motion(&event("retired", 2));
    assert_eq!(dev.pointer_buttons, 0);
    dev.handle_motion(&event("2", 2));
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_motion(&event("2", 7));
    assert_eq!(ops.lock().unwrap().last(),
        Some(&PointerOp::Absolute(destination.0, destination.1, destination.2, destination.3)));
    dev.handle_motion(&event("2", 1));
    assert_eq!(dev.pointer_buttons, 0);
    assert!(dev.click_release.is_none());
}

#[cfg(test)]
#[test]
fn niri_held_mouse_passive_hover_tracks_across_outputs_without_repress() {
    let (mut dev, ops) = niri_test_device();
    dev.emit(EV_KEY, BTN_LEFT, 1);
    let destination = dev.mapped_aim("2", 0.25, 0.75).unwrap();
    dev.handle_motion(&MotionEvent {
        display_id: "2".into(), action_event: 7, normalized_x: 0.25,
        normalized_y: 0.75, ..Default::default()
    });
    assert_eq!(*ops.lock().unwrap(),
        [PointerOp::Absolute(destination.0, destination.1, destination.2, destination.3)]);
    assert_eq!(dev.pointer_buttons, 1);
    dev.release_buttons();
    assert_eq!(dev.pointer_buttons, 0);
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeDragOp {
    Aim(u32, u32, u32, u32),
    Key(u16, bool),
    Frame,
}

#[cfg(test)]
fn trace_native_drag(dev: &mut VirtualInputDevice) -> std::sync::Arc<std::sync::Mutex<Vec<NativeDragOp>>> {
    struct Trace(std::sync::Arc<std::sync::Mutex<Vec<NativeDragOp>>>);
    impl PointerBackend for Trace {
        fn native(&self) -> bool { true }
        fn absolute_norm(&mut self, _: &mut Vec<InputEvent>, _: f32, _: f32) { unreachable!() }
        fn absolute(&mut self, _: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
            self.0.lock().unwrap().push(NativeDragOp::Aim(x, y, w, h));
        }
        fn relative(&mut self, _: &mut Vec<InputEvent>, _: f64, _: f64) { unreachable!() }
        fn button(&mut self, _: &mut Vec<InputEvent>, code: u16, down: bool) {
            self.0.lock().unwrap().push(NativeDragOp::Key(code, down));
        }
        fn scroll(&mut self, _: &mut Vec<InputEvent>, _: bool, _: f64, _: bool) { unreachable!() }
        fn frame(&mut self) { self.0.lock().unwrap().push(NativeDragOp::Frame); }
    }
    let ops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    dev.pointer = Box::new(Trace(ops.clone()));
    ops
}

#[cfg(test)]
fn native_drag_trace(ops: &std::sync::Mutex<Vec<NativeDragOp>>) -> Vec<NativeDragOp> {
    ops.lock().unwrap().clone()
}

#[cfg(test)]
fn native_drag_motion(id: &str, action_event: i32, normalized_x: f32) -> MotionEvent {
    MotionEvent {
        display_id: id.into(),
        action_event,
        normalized_x,
        normalized_y: 0.5,
        ..Default::default()
    }
}

#[cfg(test)]
#[test]
fn native_drag_crossing_hover_keeps_origin_and_button_order_on_round_trip() {
    use NativeDragOp::*;
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};

    for cursor in [CursorPolicy::OnInput, CursorPolicy::Always] {
        let (mut dev, _) = niri_test_device();
        let ops = trace_native_drag(&mut dev);
        dev.set_cursor_policy(cursor);
        // Different logical sizes (portrait and scaled landscape) plus stream padding.
        dev.set_display_stream_x_scale("1", 1200, 16);
        let from_x = dev.pad_x("1", 0.5);
        let aim = |id| {
            let (x, y, w, h) = dev.mapped_aim(id, 0.5, 0.5).unwrap();
            Aim(x, y, w, h)
        };
        let (from, to, back) = (aim("1"), aim("2"), aim("1"));
        dev.handle_motion(&native_drag_motion("1", 0, from_x));
        // Passive local jitter and a duplicate DOWN must not retarget the grab.
        dev.handle_motion(&native_drag_motion("1", 7, from_x + 0.001));
        dev.handle_motion(&native_drag_motion("2", 0, 0.5));
        dev.handle_motion(&native_drag_motion("2", 2, -1.0));
        dev.handle_motion(&native_drag_motion("2", 2, f32::NAN));
        dev.handle_motion(&native_drag_motion("retired", 2, 0.5));
        assert_eq!(native_drag_trace(&ops), [from.clone(), Frame]);
        // The next screen may start reporting hover, rather than a contact MOVE.
        dev.handle_multi_motion(&MultiMotionEvent {
            display_id: "2".into(),
            action_masked: 9,
            pointers: vec![MultiMotionPointer {
                x_norm: 0.5,
                y_norm: 0.5,
                ..Default::default()
            }],
            ..Default::default()
        });
        dev.handle_touch(&MultipleTouchEvent {
            display_id: "1".into(),
            events: vec![TouchEvent {
                event_type: TouchEventType::KTouchEventTypeHover as i32,
                pos_x: from_x,
                pos_y: 0.5,
                ..Default::default()
            }],
        });
        dev.handle_motion(&native_drag_motion("retired", 1, f32::NAN));
        assert_eq!(native_drag_trace(&ops), [
            from.clone(), Frame, from, Frame, Key(BTN_LEFT, true), Frame, to, Frame, back, Frame,
            Key(BTN_LEFT, false), Frame,
        ]);
        assert_eq!(dev.pointer_buttons, 0);
        assert!(dev.press.is_none() && !dev.click_release_pending());
    }
}

#[cfg(test)]
#[test]
fn native_drag_synthesized_right_click_does_not_mask_held_mouse_left() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    let now = input_now();
    dev.click(BTN_RIGHT, now);
    dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, true));
    ops.lock().unwrap().clear();
    dev.handle_motion(&native_drag_motion("2", 7, 0.5));
    let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
    assert_eq!(native_drag_trace(&ops), [Aim(x, y, w, h), Frame]);
    dev.flush_click_release(Some(now + CLICK_HOLD));
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, false));
    assert_eq!(dev.pointer_buttons, 0);
}

#[cfg(test)]
#[test]
fn native_drag_pending_invalid_up_and_active_cancel_do_not_click() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    dev.handle_motion(&native_drag_motion("retired", 1, -1.0));
    assert!(dev.press.is_none() && !dev.click_release_pending());
    assert!(!native_drag_trace(&ops).iter().any(|op| matches!(op, Key(_, true))));

    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    dev.handle_motion(&native_drag_motion("2", 7, 0.5));
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_motion(&native_drag_motion("2", 3, 0.5));
    assert!(dev.press.is_none() && !dev.click_release_pending());
    assert_eq!(dev.pointer_buttons, 0);
    ops.lock().unwrap().clear();
    dev.handle_motion(&native_drag_motion("1", 7, 0.5));
    dev.handle_motion(&native_drag_motion("1", 1, 0.5));
    assert!(!native_drag_trace(&ops).iter().any(|op| matches!(op, Key(_, true))));
}

#[cfg(test)]
fn controller_seam_motion(side: i32, id: &str, action: i32, x: f32) -> MotionEvent {
    MotionEvent {
        device_id: 100001 + side,
        ..native_drag_motion(id, action, x)
    }
}

#[cfg(test)]
fn controller_seam_sample(
    dev: &mut VirtualInputDevice,
    side: SideType,
    timestamp_ms: i64,
    active: bool,
    held: bool,
) {
    dev.handle_controller_button(&ControllerButtonEvent {
        hand_side: side as i32,
        timestamp_ms,
        active,
        state: if held { CONTROLLER_BUTTON_MASKS[3] } else { 0 },
        ..Default::default()
    }, false);
}

#[cfg(test)]
fn controller_seam_drag(
    dev: &mut VirtualInputDevice,
    now: Instant,
    sample: Option<Duration>,
) {
    TEST_NOW.with(|c| c.set(now));
    if sample.is_some() {
        controller_seam_sample(dev, SideType::KSideLeft, 100, true, true);
    }
    // Normally the physical report arrives just before the Android view DOWN.
    TEST_NOW.with(|c| c.set(now + sample.unwrap_or(Duration::from_millis(35))));
    dev.handle_motion(&controller_seam_motion(0, "1", 0, 0.5));
    TEST_NOW.with(|c| c.set(now + Duration::from_millis(1200)));
    dev.handle_motion(&controller_seam_motion(0, "1", 2, 0.95));
    assert_eq!(dev.pointer_buttons, 1);
}

#[cfg(test)]
#[test]
fn controller_seam_is_enabled_by_default_only_for_native_pointer() {
    const SETTING: &str = "PICO_NIRI_CONTROLLER_SEAM_HOLD";
    const CHILD: &str = "PICO_TEST_EXPECT_NATIVE_SEAM";
    let expected = match std::env::var(CHILD).as_deref() {
        Ok("1") => true,
        Ok("0") => false,
        _ => {
            // Exercise real startup settings without mutating the process env
            // shared with other tests (including under the standard harness).
            for (override_value, expected) in [(None, "1"), (Some("0"), "0"), (Some("1"), "1")] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap());
                child.args(["--exact", "desktop::input::controller_seam_is_enabled_by_default_only_for_native_pointer"])
                    .env(CHILD, expected);
                if let Some(value) = override_value {
                    child.env(SETTING, value);
                } else {
                    child.env_remove(SETTING);
                }
                let output = child.output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(output.status.success() && stdout.contains("1 passed"),
                    "setting {override_value:?}: {stdout}\n{}", String::from_utf8_lossy(&output.stderr));
            }
            return;
        }
    };
    assert!(!VirtualInputDevice::inactive().native_seam.enabled);
    let (fixture, ops) = niri_test_device();
    let mut dev = VirtualInputDevice::with_backend(None, Box::new(RecordingPointer(ops)), TouchConfig::default(), false);
    dev.outputs = fixture.outputs.clone();
    dev.rects = fixture.rects.clone();
    dev.bounds = fixture.bounds;
    assert_eq!(dev.native_seam.enabled, expected);

    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
    assert_eq!(dev.pointer_release_pending(), expected);
    assert_eq!(dev.pointer_buttons, u8::from(expected));
    if expected {
        dev.handle_motion(&controller_seam_motion(0, "2", 0, 0.5));
        assert!(!dev.pointer_release_pending());
        assert_eq!(dev.pointer_buttons, 1);
        controller_seam_sample(&mut dev, SideType::KSideLeft, 1300, true, false);
    }
    assert_eq!(dev.pointer_buttons, 0);
    assert_eq!(native_drag_trace(&trace).into_iter().filter_map(|op| match op {
        NativeDragOp::Key(BTN_LEFT, down) => Some(down),
        _ => None,
    }).collect::<Vec<_>>(), [true, false]);
}

#[cfg(test)]
#[test]
fn controller_seam_keeps_unqualified_rays_on_the_ordinary_pointer_path() {
    // A controller without independent telemetry and bare-hand pinch both
    // release immediately, without hiding a later packet from either ray.
    for (device, telemetry) in [(100001, false), (100003, true)] {
        let (mut dev, _) = niri_test_device();
        dev.native_seam.enabled = true;
        let trace = trace_native_drag(&mut dev);
        let event = |id, action, x| MotionEvent { device_id: device, ..native_drag_motion(id, action, x) };
        if telemetry {
            controller_seam_sample(&mut dev, SideType::KSideLeft, 100, true, true);
        }
        dev.handle_motion(&event("1", 0, 0.5));
        dev.handle_motion(&event("1", 2, 0.95));
        assert_eq!(dev.pointer_buttons, 1);
        // Some input paths do not preserve the device tag on the final UP.
        dev.handle_motion(&native_drag_motion("1", 1, 0.95));
        assert_eq!(dev.pointer_buttons, 0);
        assert!(!dev.pointer_release_pending());
        let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
        dev.handle_motion(&event("2", 1, 0.5));
        assert!(native_drag_trace(&trace).ends_with(&[NativeDragOp::Aim(x, y, w, h), NativeDragOp::Frame]));
    }
}

#[cfg(test)]
#[test]
fn edge_only_controller_report_precedes_view_down_and_does_not_heartbeat() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
    let aim = |id| {
        let (x, y, w, h) = dev.mapped_aim(id, 0.5, 0.5).unwrap();
        Aim(x, y, w, h)
    };
    let (output2, output1) = (aim("2"), aim("1"));

    // XRShell clamps off-window, then the view forwards a plausible UP using
    // last good XY. A stationary held trigger emitted just one state report.
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
    dev.handle_motion(&controller_seam_motion(0, "1", 10, 0.95));
    dev.handle_motion(&controller_seam_motion(0, "", 4, -1.0));
    dev.handle_motion(&controller_seam_motion(0, "retired", 2, f32::NAN));
    assert_eq!(dev.pointer_buttons, 1, "same-hand physical trigger never released");
    assert!(dev.pointer_release_pending());
    trace.lock().unwrap().clear();

    TEST_NOW.with(|c| c.set(start + Duration::from_millis(2220)));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 99, true, false);
    controller_seam_sample(&mut dev, SideType::KSideRight, 2100, true, false);
    dev.handle_motion(&controller_seam_motion(1, "2", 1, 0.5));
    dev.handle_motion(&controller_seam_motion(1, "2", 7, 0.5));
    dev.handle_motion(&controller_seam_motion(1, "2", 3, 0.5));
    dev.tick_click_release();
    assert_eq!(dev.pointer_buttons, 1);
    assert!(native_drag_trace(&trace).is_empty());
    dev.handle_motion(&controller_seam_motion(0, "2", 0, 0.5)); // first valid re-entry
    assert!(!dev.pointer_release_pending());

    // Passing the earlier gap deadline after re-entry must not drop the
    // grab. A new gap has a new deadline and accepts either DOWN or MOVE.
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(4000)));
    dev.tick_click_release();
    assert_eq!(dev.pointer_buttons, 1);
    dev.handle_motion(&controller_seam_motion(0, "2", 1, 0.5));
    dev.handle_motion(&controller_seam_motion(0, "1", 2, 0.5));
    assert_eq!(native_drag_trace(&trace), [output2, Frame, output1, Frame]);
    dev.handle_motion(&controller_seam_motion(0, "1", 10, 0.5));
    dev.handle_motion(&controller_seam_motion(0, "", 2, -1.0));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 4100, true, false);
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.pointer_release_pending());
    assert!(dev.press.is_none());
    let ended = native_drag_trace(&trace);
    assert_eq!(&ended[ended.len() - 2..], [Key(BTN_LEFT, false), Frame]);
    // Physical release may precede Android's delayed UP; don't warp back.
    dev.handle_motion(&controller_seam_motion(0, "2", 1, 0.75));
    dev.tick_click_release();
    assert_eq!(native_drag_trace(&trace), ended);
}

#[cfg(test)]
#[test]
fn controller_seam_dropped_release_has_a_bounded_gap_not_renewed_by_hover_or_reports() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
    dev.handle_motion(&controller_seam_motion(0, "1", 10, 0.95));
    assert!(dev.pointer_release_pending());
    // New samples (even same-hand held) and stray passive hover are not
    // an active contact re-entry and must not extend the deadline.
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(3199)));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 3000, true, true);
    controller_seam_sample(&mut dev, SideType::KSideRight, 3000, true, true);
    dev.handle_motion(&controller_seam_motion(0, "2", 7, 0.5));
    dev.handle_motion(&controller_seam_motion(0, "", 4, -1.0));
    dev.tick_click_release();
    assert_eq!(dev.pointer_buttons, 1);
    trace.lock().unwrap().clear();
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(3200)));
    dev.tick_click_release();
    controller_seam_sample(&mut dev, SideType::KSideLeft, 3001, true, true);
    dev.tick_click_release();
    assert_eq!(native_drag_trace(&trace), [Key(BTN_LEFT, false), Frame]);
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.pointer_release_pending());
}

#[cfg(test)]
#[test]
fn controller_seam_does_not_bind_old_or_unrelated_edges_or_delay_stationary_taps() {
    let quick = Duration::from_millis(35);
    let unrelated = CONTROLLER_EDGE_WINDOW + Duration::from_millis(1);
    for (enabled, sample) in [(false, Some(quick)), (true, None), (true, Some(unrelated))] {
        let (mut dev, _) = niri_test_device();
        dev.native_seam.enabled = enabled;
        let trace = trace_native_drag(&mut dev);
        let start = input_now();
        controller_seam_drag(&mut dev, start, sample);
        // A newer report whose trigger is still down is not a fresh edge
        // and cannot silently enroll a previous (already held) gesture.
        controller_seam_sample(&mut dev, SideType::KSideLeft, 2000, true, sample.is_some());
        controller_seam_sample(&mut dev, SideType::KSideRight, 2000, true, true);
        dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
        assert_eq!(dev.pointer_buttons, 0);
        assert!(!dev.pointer_release_pending());
        assert!(native_drag_trace(&trace).contains(&NativeDragOp::Key(BTN_LEFT, false)));
    }

    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let trace = trace_native_drag(&mut dev);
    let start = input_now();
    dev.handle_motion(&controller_seam_motion(0, "1", 0, 0.5));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 101, true, true);
    TEST_NOW.with(|c| c.set(start + LONG_PRESS_MIN));
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.5));
    TEST_NOW.with(|c| c.set(start + LONG_PRESS_MIN + CLICK_HOLD));
    dev.tick_click_release();
    let keys: Vec<_> = native_drag_trace(&trace).into_iter().filter(|op| matches!(op, NativeDragOp::Key(..))).collect();
    assert_eq!(keys, [NativeDragOp::Key(BTN_RIGHT, true), NativeDragOp::Key(BTN_RIGHT, false)]);
}

#[cfg(test)]
#[test]
fn controller_seam_accepts_a_nearby_edge_after_view_down_and_honors_a_known_release() {
    let (mut dev, _) = niri_test_device();
    dev.native_seam.enabled = true;
    let start = input_now();
    dev.handle_motion(&controller_seam_motion(0, "1", 0, 0.5));
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(40)));
    controller_seam_sample(&mut dev, SideType::KSideLeft, 40, true, true);
    dev.handle_motion(&controller_seam_motion(0, "1", 2, 0.95));
    TEST_NOW.with(|c| c.set(start + Duration::from_millis(1200)));
    // Here physical UP is already known before the Android view UP. No
    // wait for the gap timer and no qualified physical hold remains.
    controller_seam_sample(&mut dev, SideType::KSideLeft, 1200, true, false);
    dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.pointer_release_pending());
}

#[cfg(test)]
#[test]
fn controller_seam_cancel_disconnect_and_controller_loss_release_once_and_isolate_sessions() {
    use NativeDragOp::*;
    for end in 0..5 {
        let (mut dev, _) = niri_test_device();
        let (mut other, _) = niri_test_device();
        dev.native_seam.enabled = true;
        other.native_seam.enabled = true;
        let trace = trace_native_drag(&mut dev);
        let start = input_now();
        controller_seam_drag(&mut dev, start, Some(Duration::from_millis(35)));
        dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.95));
        assert!(dev.pointer_release_pending());
        trace.lock().unwrap().clear();
        controller_seam_sample(&mut other, SideType::KSideLeft, 801, true, false);
        other.release_buttons();
        assert!(native_drag_trace(&trace).is_empty());
        match end {
            0 => dev.handle_motion(&controller_seam_motion(0, "1", 3, 0.5)),
            1 => dev.handle_motion(&native_drag_motion("", 3, -1.0)),
            2 => dev.handle_input_device(&InputDeviceEvent::default()), // transport reset
            3 => controller_seam_sample(&mut dev, SideType::KSideLeft, 802, false, false),
            _ => dev.pause_desktop_pointer(),
        }
        assert_eq!(dev.pointer_buttons, 0);
        assert!(!dev.pointer_release_pending());
        dev.handle_motion(&controller_seam_motion(0, "1", 1, 0.5));
        dev.tick_click_release();
        let left: Vec<_> = native_drag_trace(&trace).into_iter()
            .filter(|op| matches!(op, Key(BTN_LEFT, _))).collect();
        assert_eq!(left, [Key(BTN_LEFT, false)]);
    }
}

#[cfg(test)]
#[test]
fn controller_seam_diagnostic_filter_only_writes_opt_in_metadata() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    struct Writer(Arc<Mutex<Vec<u8>>>);
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }

    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = bytes.clone();
    let subscriber = tracing_subscriber::fmt().without_time().with_ansi(false)
        .with_env_filter("off,pico_connect_linux::input_seam=info")
        .with_writer(move || Writer(writer.clone())).finish();
    tracing::subscriber::with_default(subscriber, || {
        let (mut dev, _) = niri_test_device();
        let panel = "private-label-not-for-diagnostics";
        dev.outputs.insert(panel.to_string(), "DP-1".to_string());
        let sample = controller_seam_motion(0, panel, 0, 0.731842);
        dev.trace_seam_controller_ingress(false, true);
        dev.handle_motion(&controller_seam_motion(0, panel, 10, 0.731842));
        assert!(bytes.lock().unwrap().is_empty());

        dev.native_seam.trace = true;
        dev.native_seam.enabled = true;
        dev.trace_seam_controller_ingress(false, true);
        controller_seam_sample(&mut dev, SideType::KSideLeft, 7777, true, true);
        dev.handle_motion(&sample);
        dev.handle_motion(&controller_seam_motion(0, panel, 2, 0.951240));
        dev.handle_motion(&controller_seam_motion(0, panel, 10, 0.951240));
        controller_seam_sample(&mut dev, SideType::KSideLeft, 7778, true, false);
    });
    let copy = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(copy.contains("controller_ingress") && copy.contains("gap_retained"));
    assert!(copy.contains("left_button") && copy.contains("down=false"));
    for private in ["private-label-", "0.731842", "0.95124", "100001", "7777", "DP-1"] {
        assert!(!copy.contains(private), "trace included a private test field");
    }
}

#[cfg(test)]
#[test]
fn native_drag_destination_up_can_complete_crossing_without_a_move() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    let (x, y, w, h) = dev.mapped_aim("1", 0.5, 0.5).unwrap();
    let (dx, dy, dw, dh) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    dev.handle_motion(&native_drag_motion("2", 1, 0.5));
    assert_eq!(native_drag_trace(&ops), [
        Aim(x, y, w, h), Frame, Key(BTN_LEFT, true), Frame,
        Aim(dx, dy, dw, dh), Frame, Key(BTN_LEFT, false), Frame,
    ]);
    assert_eq!(dev.pointer_buttons, 0);
    assert!(!dev.click_release_pending());
}

#[cfg(test)]
#[test]
fn native_drag_stationary_long_press_remains_right_click_at_origin() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    dev.set_cursor_policy(CursorPolicy::Always);
    let now = input_now();
    let (x, y, w, h) = dev.mapped_aim("1", 0.5, 0.5).unwrap();
    dev.handle_motion(&native_drag_motion("1", 0, 0.5));
    TEST_NOW.with(|c| c.set(now + LONG_PRESS_MIN));
    dev.handle_motion(&native_drag_motion("1", 7, 0.501));
    dev.handle_motion(&native_drag_motion("retired", 7, 0.5));
    dev.handle_motion(&native_drag_motion("1", 1, 0.5));
    TEST_NOW.with(|c| c.set(now + LONG_PRESS_MIN + CLICK_HOLD));
    dev.tick_click_release();
    let actions: Vec<_> = ops.lock().unwrap().iter().filter(|op| **op != Frame).cloned().collect();
    assert_eq!(actions, [
        Aim(x, y, w, h), Aim(x, y, w, h), Key(BTN_RIGHT, true), Key(BTN_RIGHT, false),
    ]);
    assert_eq!(dev.pointer_buttons, 0);
}

#[cfg(test)]
#[test]
fn native_drag_raw_mouse_down_finishes_same_button_click_before_taking_over() {
    use NativeDragOp::*;
    let (mut dev, _) = niri_test_device();
    let ops = trace_native_drag(&mut dev);
    let now = input_now();
    for multi in [false, true] {
        dev.click(BTN_LEFT, now);
        if multi {
            dev.handle_multi_motion(&MultiMotionEvent {
                display_id: "1".into(),
                action_masked: 11,
                buttons: Some(1),
                pointers: vec![crate::proto::ps_rpc::pico_connect::MultiMotionPointer {
                    tool_type: 3,
                    x_norm: 0.5,
                    y_norm: 0.5,
                    ..Default::default()
                }],
                ..Default::default()
            });
        } else {
            dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, true));
        }
        dev.flush_click_release(Some(now + CLICK_HOLD));
        assert_eq!(dev.pointer_buttons, 1);
        let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.5).unwrap();
        dev.handle_motion(&native_drag_motion("2", 7, 0.5));
        assert_eq!(native_drag_trace(&ops).last(), Some(&Frame));
        assert!(native_drag_trace(&ops).contains(&Aim(x, y, w, h)));
        dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, 1, false));
        let keys: Vec<_> = ops.lock().unwrap().iter().filter(|op| matches!(op, Key(..))).cloned().collect();
        assert_eq!(keys, [Key(BTN_LEFT, true), Key(BTN_LEFT, false), Key(BTN_LEFT, true), Key(BTN_LEFT, false)]);
        assert_eq!(dev.pointer_buttons, 0);
        ops.lock().unwrap().clear();
    }
}

#[cfg(test)]
#[test]
fn joystick_scroll_stops_after_untagged_hover_exit() {
    let (mut dev, ops) = niri_test_device();
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 7,
        normalized_x: 0.4,
        normalized_y: 0.6,
        ..Default::default()
    });
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 10,
        normalized_x: 0.4,
        normalized_y: 0.6,
        ..Default::default()
    });
    assert!(ops.lock().unwrap().is_empty());

    dev.handle_controller_button(
        &ControllerButtonEvent {
            hand_side: SideType::KSideRight as i32,
            active: true,
            joystick_y: -0.8,
            ..Default::default()
        },
        false,
    );
    dev.tick_joystick_scroll();
    assert!(ops.lock().unwrap().is_empty(), "an explicit ray exit must not scroll or re-aim at the old panel");
}

#[cfg(test)]
fn stick_ray(dev: &mut VirtualInputDevice, side: i32, id: &str, action_event: i32, x: f32) {
    dev.handle_motion(&MotionEvent {
        device_id: 100001 + side,
        display_id: id.to_owned(),
        action_event,
        normalized_x: x,
        normalized_y: 0.5,
        ..Default::default()
    });
}

#[cfg(test)]
fn stick_report(dev: &mut VirtualInputDevice, hand: SideType, y: f32, state: u32, timestamp_ms: i64) {
    dev.handle_controller_button(&ControllerButtonEvent {
        hand_side: hand as i32,
        active: true,
        state,
        joystick_y: y,
        timestamp_ms,
        ..Default::default()
    }, false);
}

#[cfg(test)]
pub(crate) fn niri_input_fixture() -> VirtualInputDevice {
    niri_test_device().0
}

#[cfg(test)]
#[test]
fn stick_focus_preserves_other_hand_and_resumes_in_panel_without_center() {
    use SideType::{KSideLeft as L, KSideRight as R};
    let (mut dev, ops) = niri_test_device();
    stick_ray(&mut dev, 1, "2", 9, 0.25);
    stick_ray(&mut dev, 0, "1", 9, 0.6);
    stick_report(&mut dev, R, -0.65, 0, 10);
    stick_report(&mut dev, L, -0.95, 0, 10);
    dev.tick_joystick_scroll();
    assert_eq!(dev.joystick.active_hand, Some(0));

    stick_ray(&mut dev, 0, "1", 10, 0.6);
    assert!(!dev.joystick.scrolling);
    stick_report(&mut dev, L, -0.95, 0, 11); // Left still held outside.
    ops.lock().unwrap().clear();
    dev.tick_joystick_scroll();
    let (x, y, w, h) = dev.mapped_aim("2", 0.25, 0.5).unwrap();
    assert_eq!(ops.lock().unwrap().first(), Some(&PointerOp::Absolute(x, y, w, h)));
    assert_eq!(dev.joystick.active_hand, Some(1));
    assert!(dev.joystick.left.is_none());

    stick_ray(&mut dev, 0, "2", 9, 0.7);
    stick_report(&mut dev, L, -0.95, 0, 12);
    assert!(dev.joystick.left.is_some(), "a fresh in-panel report must scroll without a center packet");
    dev.tick_joystick_scroll();
    assert_eq!(dev.joystick.active_hand, Some(0));

    // An overlapping exit from the old panel cannot invalidate the new hit.
    stick_ray(&mut dev, 0, "1", 10, 0.6);
    assert!(!dev.stick_focus.outside(0));
    assert!(dev.joystick.left.is_some());
}

#[cfg(test)]
#[test]
fn stick_focus_discards_a_pending_flick_and_releases_only_its_chord() {
    use SideType::KSideLeft as L;
    let (mut dev, mut wire) = emulated_input();
    dev.outputs.insert("1".into(), "DP-1".into());
    let mut tuning = DesktopInputTuning { stick_flick: [true, false], ..Default::default() };
    tuning.set_binding(0, STICK_CLICK, &[29, 30]);
    tuning.set_binding(0, 1, &[48]);  // Another controller button stays held across the exit.
    tuning.set_binding(0, STICK_FIRST + 1, &[46]); // y < 0: down flick, C.
    dev.apply_input_tuning(&tuning);
    let stick = CONTROLLER_BUTTON_MASKS[STICK_CLICK];
    let other = CONTROLLER_BUTTON_MASKS[1];
    stick_ray(&mut dev, 0, "1", 9, 0.5);
    stick_report(&mut dev, L, 0.0, stick | other, 100);
    stick_report(&mut dev, L, -0.98, stick | other, 200);
    assert!(matches!(dev.flick[0].phase, FlickPhase::Returning { .. }));
    stick_ray(&mut dev, 0, "", 4, -1.0);
    assert!(dev.controller_held[0][STICK_CLICK].is_empty());
    assert_eq!(dev.controller_held[0][1], [48]);
    stick_report(&mut dev, L, 0.0, stick | other, 260); // Center outside; not a completed flick.
    stick_ray(&mut dev, 0, "1", 9, 0.5);
    stick_report(&mut dev, L, -0.98, stick | other, 300);
    stick_report(&mut dev, L, 0.0, stick | other, 360); // A genuinely new flick after re-entry.
    assert!(dev.controller_held[0][STICK_CLICK].is_empty()); // Still the old click.
    stick_report(&mut dev, L, 0.0, 0, 400);
    stick_report(&mut dev, L, 0.0, stick, 450);
    stick_report(&mut dev, L, 0.0, 0, 500);

    drop(dev);
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut wire, &mut buf).unwrap();
    let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == EV_KEY).map(|e| (e.1, e.2)).collect();
    assert_eq!(keys, [
        (48,1), (29,1), (30,1), (30,0), (29,0), (46,1), (46,0), (48,0),
        (29,1), (30,1), (30,0), (29,0),
    ]);
}

#[cfg(test)]
#[test]
fn stick_focus_rejects_retired_unmapped_and_reordered_rays_until_a_real_hit() {
    use SideType::KSideLeft as L;
    let (mut dev, _) = niri_test_device();
    let ids = ["1".to_string(), "2".to_string()];
    dev.set_stick_streams(ids.iter());
    let ray = |id: &str, action_event, timestamp_ms, x| MotionEvent {
        display_id: id.to_owned(), device_id: 100001, timestamp_ms, action_event,
        normalized_x: x, normalized_y: 0.5, ..Default::default()
    };
    dev.handle_motion(&ray("1", 9, 1, 0.6));
    stick_report(&mut dev, L, 0.0, 0, 1);
    dev.set_stick_streams(ids[1..].iter()); // still in the OS layout; no longer streamed
    dev.handle_motion(&ray("1", 7, 2, 0.6));
    assert!(dev.stick_focus.outside(0));
    dev.handle_motion(&ray("2", 9, 3, 0.6));
    dev.handle_motion(&ray("2", 10, 2, 0.6)); // delayed event for same panel
    dev.handle_motion(&ray("1", 7, 4, 0.6)); // delayed packet for retired panel
    assert!(!dev.stick_focus.outside(0));
    dev.handle_motion(&ray("2", 2, 5, f32::NAN)); // explicit no hit
    stick_report(&mut dev, L, -0.90, 0, 5);
    assert!(!dev.joystick_scroll_active());
    dev.handle_motion(&ray("2", 9, 6, 0.6));
    stick_report(&mut dev, L, 0.0, 0, 6);
    stick_report(&mut dev, L, -0.90, 0, 7);
    assert!(dev.joystick_scroll_active());

    dev.handle_input_device(&InputDeviceEvent::default());
    stick_report(&mut dev, L, -0.90, 0, 8);
    assert!(!dev.joystick_scroll_active());
    let (mut reconnected, _) = niri_test_device();
    stick_report(&mut reconnected, L, -0.90, 0, 8); // Old firmware with no ray metadata.
    assert!(reconnected.joystick_scroll_active());
}

#[cfg(test)]
#[test]
fn stick_focus_gates_tagged_axis_without_swallowing_the_raw_mouse_wheel() {
    let (mut dev, ops) = niri_test_device();
    stick_ray(&mut dev, 0, "1", 9, 0.5);
    stick_ray(&mut dev, 0, "1", 10, 0.5);
    let axis = |device_id| MotionEvent {
        device_id, display_id: "1".into(), action_event: 8,
        axis_type: 9, axis_value: 1, ..Default::default()
    };
    dev.handle_motion(&axis(100001));
    assert!(ops.lock().unwrap().is_empty());
    dev.handle_input_device(&InputDeviceEvent {
        r#type: InputDeviceType::KInputDeviceMouse as i32, keycode: 101,
        relative: Some(crate::proto::ps_rpc::Vector { y: 1.0, ..Default::default() }),
        ..Default::default()
    });
    assert!(ops.lock().unwrap().iter().any(|op| matches!(op, PointerOp::Scroll { .. })));
    ops.lock().unwrap().clear();
    stick_ray(&mut dev, 0, "1", 9, 0.5);
    dev.handle_motion(&axis(100001)); // An axis-only headset has no analog-center packet.
    assert!(ops.lock().unwrap().iter().any(|op| matches!(op, PointerOp::Scroll { .. })));
}

#[cfg(test)]
#[test]
fn stick_focus_recovers_from_a_positioned_axis_report_without_hover_enter() {
    use SideType::KSideLeft as L;
    let (mut dev, ops) = niri_test_device();
    let ids = ["1".to_string(), "2".to_string()];
    dev.set_stick_streams(ids.iter());
    dev.handle_motion(&MotionEvent {
        device_id: 100001, display_id: "1".into(), action_event: 10, timestamp_ms: 20,
        ..Default::default()
    });
    stick_report(&mut dev, L, -0.9, 0, 21);
    let axis = |timestamp_ms, x, y| MotionEvent {
        device_id: 100001, display_id: "2".into(), action_event: 8,
        axis_type: 9, axis_value: 1, timestamp_ms, normalized_x: x, normalized_y: y,
        ..Default::default()
    };
    dev.handle_motion(&axis(19, 0.5, 0.6)); // stale positioned report
    dev.handle_motion(&axis(22, 0.0, 0.0)); // delta only, not a new hit
    assert!(ops.lock().unwrap().is_empty());
    dev.handle_motion(&axis(23, 0.5, 0.6));
    assert!(ops.lock().unwrap().iter().any(|op| matches!(op, PointerOp::Scroll { .. })));
    assert!(!dev.stick_focus.outside(0));
}

#[cfg(test)]
#[test]
fn stick_focus_does_not_mute_active_stream_without_an_output_mapping() {
    use SideType::KSideLeft as L;
    let (mut dev, _) = niri_test_device();
    let id = "awaiting-layout".to_string();
    dev.set_stick_streams([&id].into_iter());
    stick_ray(&mut dev, 0, &id, 9, 0.5);
    stick_report(&mut dev, L, -0.9, 0, 1);
    assert!(dev.joystick_scroll_active());
    stick_ray(&mut dev, 0, "", 7, 0.5); // missing metadata, not evidence of departure
    stick_report(&mut dev, L, -0.9, 0, 2);
    assert!(dev.joystick_scroll_active());
    stick_ray(&mut dev, 0, &id, 10, 0.5);
    assert!(!dev.joystick_scroll_active());
}

#[cfg(test)]
#[test]
fn axis_only_motion_scroll_uses_latest_hover() {
    let (mut dev, ops) = niri_test_device();
    for action in [0, 1] {
        dev.handle_motion(&MotionEvent {
            display_id: "1".to_string(),
            action_event: action,
            normalized_x: 0.2,
            normalized_y: 0.2,
            ..Default::default()
        });
    }
    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 7,
        normalized_x: 0.5,
        normalized_y: 0.5,
        ..Default::default()
    });
    ops.lock().unwrap().clear();

    dev.handle_motion(&MotionEvent {
        display_id: "2".to_string(),
        action_event: 8,
        axis_type: 9,
        axis_value: -1,
        normalized_x: 0.0,
        normalized_y: 0.0,
        ..Default::default()
    });
    let expected = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.5, 0.5).unwrap();
    let log = ops.lock().unwrap();
    assert_eq!(
        log[0],
        PointerOp::Absolute(expected.0, expected.1, expected.2, expected.3)
    );
    assert!(log.iter().any(|op| matches!(
        op,
        PointerOp::Scroll {
            horizontal: false,
            continuous: false
        }
    )));
}

#[cfg(test)]
#[test]
fn multi_motion_and_touch_hover_update_scroll_aim() {
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};

    let (mut dev, ops) = niri_test_device();
    dev.handle_multi_motion(&MultiMotionEvent {
        display_id: "2".to_string(),
        action_masked: 7,
        action_index: 0,
        pointer_count: 1,
        pointers: vec![MultiMotionPointer {
            pointer_id: 0,
            x_norm: 0.25,
            y_norm: 0.75,
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(ops.lock().unwrap().is_empty());

    dev.handle_controller_button(
        &ControllerButtonEvent {
            hand_side: SideType::KSideRight as i32,
            active: true,
            joystick_y: -0.8,
            ..Default::default()
        },
        false,
    );
    dev.tick_joystick_scroll();
    let expected_mm = point_with_bounds(&dev.rects, dev.bounds, "HDMI-A-1", 0.25, 0.75).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(expected_mm.0, expected_mm.1, expected_mm.2, expected_mm.3)
    );
    ops.lock().unwrap().clear();

    dev.handle_touch(&MultipleTouchEvent {
        display_id: "1".to_string(),
        events: vec![TouchEvent {
            timestamp: 1,
            event_type: TouchEventType::KTouchEventTypeHover as i32,
            pos_x: 0.7,
            pos_y: 0.4,
        }],
    });
    assert!(ops.lock().unwrap().is_empty());

    dev.tick_joystick_scroll();
    let expected_touch = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.7, 0.4).unwrap();
    assert_eq!(
        ops.lock().unwrap()[0],
        PointerOp::Absolute(
            expected_touch.0,
            expected_touch.1,
            expected_touch.2,
            expected_touch.3
        )
    );
}

#[cfg(test)]
#[test]
fn touch_config_resolution_and_overrides() {
    let displays = vec![
        DisplayInfo {
            display_id: "1".to_string(),
            display_name: "eDP-1".to_string(),
            main_display: true,
            ..Default::default()
        },
        DisplayInfo {
            display_id: "2".to_string(),
            display_name: "DP-1".to_string(),
            main_display: false,
            ..Default::default()
        },
    ];

    // Default is OFF even on compositor-native backends (mouse pointer mode). A stray
    // PICO_TOUCH_OUTPUT must not switch touch on by itself either.
    let def = TouchConfig::default();
    assert!(!def.should_enable(true, None));
    assert!(!def.should_enable(false, None));
    assert!(!def.should_enable(false, Some("   ")));
    assert!(!def.should_enable(false, Some("DP-1")));
    assert!(!def.should_enable(true, Some("DP-1")));
    // is_explicitly_requested only answers whether this config asks for touch at all;
    // the environment variable must never be the thing that requests it.
    assert!(!def.is_explicitly_requested(None));
    // With touch disabled nothing is resolved onto an output.
    assert_eq!(def.resolve_output(None, &displays), None);
    assert_eq!(def.resolve_output(Some("dp-1"), &displays), None);

    // A config that only names an output (no explicit enable) is treated as opt-in.
    let out_only = TouchConfig {
        enabled: None,
        output: Some("DP-1".to_string()),
    };
    assert!(out_only.should_enable(false, None));
    assert_eq!(
        out_only.resolve_output(None, &displays).as_deref(),
        Some("DP-1")
    );

    // Explicit --touch without --touch-output: falls back to PICO_TOUCH_OUTPUT or primary display.
    let cli_on = TouchConfig {
        enabled: Some(true),
        output: None,
    };
    assert!(cli_on.should_enable(false, None));
    assert!(cli_on.is_explicitly_requested(None));
    assert_eq!(
        cli_on.resolve_output(None, &displays).as_deref(),
        Some("eDP-1")
    );
    assert_eq!(
        cli_on.resolve_output(Some("DP-1"), &displays).as_deref(),
        Some("DP-1")
    );

    // Explicit --touch-output: overrides PICO_TOUCH_OUTPUT and primary display.
    let cli_out = TouchConfig {
        enabled: Some(true),
        output: Some("dp-1".to_string()),
    };
    assert!(cli_out.should_enable(false, None));
    assert_eq!(
        cli_out.resolve_output(Some("eDP-1"), &displays).as_deref(),
        Some("DP-1")
    );

    // Explicit --no-touch: disables touch even on niri and when PICO_TOUCH_OUTPUT is set.
    let adaptive = TouchConfig { enabled: Some(true), output: Some("auto".into()) };
    assert!(adaptive.adaptive(None));
    assert_eq!(adaptive.resolve_output(None, &displays), None);
    assert_eq!(adaptive.resolve_output(None, &displays[..1]), Some(displays[0].display_name.clone()));
    assert_eq!(adaptive.resolve_output(None, &[]), None);
    let cli_off = TouchConfig {
        enabled: Some(false),
        output: None,
    };
    assert!(!cli_off.should_enable(true, Some("DP-1")));
    assert!(!cli_off.is_explicitly_requested(Some("DP-1")));
    assert_eq!(cli_off.resolve_output(Some("DP-1"), &displays), None);
    let off_with_saved_output = TouchConfig { enabled: Some(false), output: Some("DP-1".into()) };
    assert!(!off_with_saved_output.should_enable(true, None));
    assert_eq!(off_with_saved_output.resolve_output(None, &displays), None);
}

#[test]
fn parse_back_button_key_supports_names_codes_and_disable() {
    assert_eq!(parse_back_button_key("esc"), Ok(Some(1)));
    assert_eq!(parse_back_button_key("Escape"), Ok(Some(1)));
    assert_eq!(parse_back_button_key("KEY_ESC"), Ok(Some(1)));
    assert_eq!(parse_back_button_key("back"), Ok(Some(158)));
    assert_eq!(parse_back_button_key("KEY_BACK"), Ok(Some(158)));
    assert_eq!(parse_back_button_key("backspace"), Ok(Some(14)));
    assert_eq!(parse_back_button_key("f12"), Ok(Some(88)));
    for n in 13..=24 {
        assert_eq!(parse_back_button_key(&format!("KEY_F{n}")), Ok(Some(170 + n)));
        assert_eq!(parse_back_button_key(&format!("f{n}")), Ok(Some(170 + n)));
    }
    assert!(parse_back_button_key("f25").is_err());
    assert_eq!(parse_back_button_key("KEY_0"), Ok(Some(11)));
    assert_eq!(parse_back_button_key("158"), Ok(Some(158)));
    assert_eq!(parse_back_button_key("none"), Ok(None));
    assert_eq!(parse_back_button_key("off"), Ok(None));
    assert!(parse_back_button_key("").is_err());
    assert!(parse_back_button_key("0").is_err());
    assert!(parse_back_button_key("249").is_err());
    assert!(parse_back_button_key("unknown_key").is_err());
}

#[test]
fn xr_shell_back_button_tracks_press_release_and_ignores_other_buttons() {
    let mut dev = VirtualInputDevice {
        file: None,
        pointer: Box::new(UinputPointer::default()),
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        cursor_policy: Some(CursorPolicy::OnInput),
        last_aim: None,
        joystick: JoystickScroller::from_env(),
        stick_focus: DesktopStickFocus::default(),
        last_scroll_log: None,
        touch_config: TouchConfig::default(),
        touch: None,
        touch_target: None,
        press: None,
        native_seam: NativeControllerSeam::default(),
        pointer_buttons: 0,
        click_release: None,
        ax_held: 0,
            controller_bindings: Default::default(),
            flick: Default::default(),
            controller_held: Default::default(),
        kde_touch: None,
        long_press_min: LONG_PRESS_MIN,
        back_button_key: Some(DEFAULT_BACK_BUTTON_KEYCODE),
        back_button_down: false,
        headset_keys: Default::default(),
        stream_x_scales: HashMap::new(),
        layout_displays: Vec::new(),
        layout_gen: 0,
        layout_checked: None,
        pending: Vec::new(),
    };

    // Synthetic inDisplayRegion event (source_type = 99) or other button_ids are ignored.
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 1,
        source_type: 99,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(!dev.back_button_down);

    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 2,
        source_type: 4,
        button_id: 10004,
        active: true,
    });
    assert!(!dev.back_button_down);

    // Controller back button press/release updates state; release_buttons resets held state.
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 3,
        source_type: 4,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(dev.back_button_down);

    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 4,
        source_type: 4,
        button_id: XR_SHELL_BUTTON_BACK,
        active: false,
    });
    assert!(!dev.back_button_down);

    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 5,
        source_type: 2,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(dev.back_button_down);
    dev.release_buttons();
    assert!(!dev.back_button_down);

    // Disabled mapping does not latch back_button_down.
    dev.set_back_button_key(None);
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
        timestamp_ms: 6,
        source_type: 4,
        button_id: XR_SHELL_BUTTON_BACK,
        active: true,
    });
    assert!(!dev.back_button_down);
}

#[test]
fn padded_stream_x_unpads_pointer_and_touch_coordinates() {
    let (mut dev, ops) = niri_test_device();
    dev.set_display_stream_x_scale("1", 1200, 16);

    // Center of 1200px desktop inside 1216px padded stream (600 / 1216) -> 0.5 on DP-1.
    let center_x = 600.0 / 1216.0;
    dev.handle_motion(&MotionEvent {
        timestamp_ms: 1,
        action_event: 0,
        normalized_x: center_x,
        normalized_y: 0.5,
        display_id: "1".into(),
        ..Default::default()
    });
    let expected_center = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 0.5, 0.5).unwrap();
    assert_eq!(
        ops.lock().unwrap().as_slice(),
        &[PointerOp::Absolute(
            expected_center.0,
            expected_center.1,
            expected_center.2,
            expected_center.3,
        )]
    );

    // Right edge of 1200px desktop (1200 / 1216) and black padding (1.0) both clamp to 1.0.
    ops.lock().unwrap().clear();
    let right_edge_x = 1200.0 / 1216.0;
    for stream_x in [right_edge_x, 1.0] {
        dev.handle_multi_motion(&MultiMotionEvent {
            display_id: "1".into(),
            action_masked: 2,
            action_index: 0,
            pointers: vec![crate::proto::ps_rpc::pico_connect::MultiMotionPointer {
                pointer_id: 0,
                x_norm: stream_x,
                y_norm: 0.25,
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    let expected_edge = point_with_bounds(&dev.rects, dev.bounds, "DP-1", 1.0, 0.25).unwrap();
    let expected_op = PointerOp::Absolute(
        expected_edge.0,
        expected_edge.1,
        expected_edge.2,
        expected_edge.3,
    );
    assert_eq!(ops.lock().unwrap().as_slice(), &[expected_op.clone(), expected_op]);

    // MultipleTouchEvent hover updates last_aim using unpadded coordinates.
    dev.handle_touch(&MultipleTouchEvent {
        display_id: "1".into(),
        events: vec![crate::proto::ps_rpc::pico_connect::TouchEvent {
            event_type: TouchEventType::KTouchEventTypeHover as i32,
            pos_x: center_x,
            pos_y: 0.4,
            ..Default::default()
        }],
    });
    let (_, aim_x, aim_y) = dev.last_aim.clone().unwrap();
    assert!((aim_x - 0.5).abs() < 1e-5);
    assert!((aim_y - 0.4).abs() < 1e-5);

    // Native touch panel_position receives unpadded x before rotation.
    let unpadded = dev.unpad_x("1", center_x);
    let (px, py) = panel_position("90", unpadded, 0.4).unwrap();
    assert!((px - 0.4).abs() < 1e-5);
    assert!((py - 0.5).abs() < 1e-5);

    // Out-of-range sentinel (e.g. -1.0) is preserved rather than clamped to 0.0.
    assert_eq!(dev.unpad_x("1", -1.0), -1.0);

    // The reverse-control handoff uses the inverse transform. Normal screens
    // remain unaffected and the last active column never maps into padding.
    for x in [0.0, 0.25, 0.5, 0.75, 1.0] {
        assert!((dev.unpad_x("1", dev.pad_x("1", x)) - x).abs() < 1e-6);
        assert_eq!(dev.pad_x("2", x), x);
        assert_eq!(dev.unpad_x("2", x), x);
    }
    assert!((dev.pad_x("1", 1.0) - 1200.0 / 1216.0).abs() < 1e-6);
    assert_eq!(dev.pad_x("1", -1.0), -1.0);
    // Clearing the scale restores 1:1 mapping and invalidates cached aim.
    dev.clear_display_stream_x_scale("1");
    assert!(dev.last_aim.is_none());
    assert_eq!(dev.unpad_x("1", center_x), center_x);
}

#[cfg(test)]
#[test]
fn trigger_jitter_neither_moves_nor_cancels_a_quick_click() {
    // Measured: a 130 ms trigger pull jerked the ray by 0.04 of the panel. It is still a
    // click, at the position where the trigger went down.
    let frames = emulate_frames(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(60), 2, 0.52, 0.53),
        (Duration::from_millis(130), 1, 0.54, 0.54),
    ]);
    let keys: Vec<_> = frames
        .iter()
        .flatten()
        .filter(|e| e.0 == EV_KEY)
        .map(|e| (e.1, e.2))
        .collect();
    assert_eq!(keys, vec![(BTN_LEFT, 1), (BTN_LEFT, 0)]);
    let down = frames
        .iter()
        .position(|f| f.iter().any(|e| e.0 == EV_KEY))
        .unwrap();
    assert!(
        frames[down..].iter().flatten().all(|e| e.0 != EV_ABS),
        "the pointer must not move between press and release: {frames:?}"
    );
}

#[cfg(test)]
#[test]
fn a_drag_starts_where_the_press_went_down() {
    let frames = emulate_frames(&[
        (Duration::ZERO, 0, 0.5, 0.5),
        (Duration::from_millis(300), 2, 0.6, 0.5),
        (Duration::from_millis(400), 1, 0.6, 0.5),
    ]);
    let down = frames
        .iter()
        .position(|f| f.contains(&(EV_KEY, BTN_LEFT, 1)))
        .expect("left button pressed");
    assert!(
        frames[down].iter().all(|e| e.0 != EV_ABS),
        "press before moving: {frames:?}"
    );
    assert!(
        frames[down + 1..].iter().flatten().any(|e| e.0 == EV_ABS),
        "then the drag moves"
    );
}

#[cfg(test)]
#[test]
fn stick_scrolls_whole_wheel_notches_starting_at_once() {
    let mut acc = 0.0;
    // 10 notches/s, ticked every 16 ms: the first tick already scrolls one notch...
    assert_eq!(JoystickScroller::take_notches(&mut acc, 10.0, 0.016), 1.0);
    // ...then one notch per 100 ms.
    let total: f64 = (0..30)
        .map(|_| JoystickScroller::take_notches(&mut acc, 10.0, 0.016))
        .sum();
    assert!((4.0..=5.0).contains(&total), "{total}");
    // Reversing scrolls the other way immediately; releasing forgets the remainder.
    assert_eq!(JoystickScroller::take_notches(&mut acc, -10.0, 0.016), -1.0);
    assert_eq!(JoystickScroller::take_notches(&mut acc, 0.0, 0.016), 0.0);
    assert_eq!(acc, 0.0);
}

#[cfg(test)]
#[test]
fn kscreen_rotation_names_match_kwin_transforms() {
    // A portrait monitor turned left: a tap at the top-left of what the headset shows lands at
    // the panel's bottom-left before KWin's 90 degree transform.
    assert_eq!(panel_position("90", 0.0, 0.0), Some((0.0, 1.0)));
    assert_eq!(panel_position("Normal", 0.25, 0.75), Some((0.25, 0.75)));
}

#[cfg(test)]
#[test]
fn android_physical_keyboard_extended_keys() {
    let kind = InputDeviceType::KInputDeviceKeyboardAndroid;
    for (android, linux) in [(19, 103), (59, 42), (113, 29), (114, 97), (124, 110), (131, 59), (142, 88), (160, 96)] {
        assert_eq!(map_basic_keycode(kind, android), Some(linux));
    }
}

#[cfg(test)]
#[test]
fn bluetooth_keyboard_and_pico_ime_share_keys_without_phantom_repeats_or_early_ups() {
    use InputDeviceType::{
        KInputDeviceKeyboardUInput as Physical, KInputDeviceKeyboardWindows as Ime,
    };
    let reports = emulate_events(&[
        key_event(Physical, 54, true),
        key_event(Ime, 0xa1, true),
        key_event(Physical, 54, false),
        key_event(Physical, 54, false),
        key_event(Ime, 0xa1, false),
        key_event(Physical, 30, true),
        key_event(Physical, 30, true),
        key_event(Ime, 0x41, true),
        key_event(Physical, -1, false),
        key_event(Physical, 0, true),
        key_event(Physical, 249, true),
    ]);
    assert_eq!(
        reports,
        vec![
            vec![(EV_KEY, 54, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 54, 0), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 2), (EV_SYN, SYN_REPORT, 0)],
            vec![(EV_KEY, 30, 0), (EV_SYN, SYN_REPORT, 0)],
        ]
    );
}

#[cfg(test)]
#[test]
fn headset_keyboard_reset_and_repeat_are_protocol_events() {
    use InputDeviceType as T;
    let reports = emulate_events(&[
        key_event(T::KInputDeviceKeyboardWindows, 0xA2, true),
        key_event(T::KInputDeviceKeyboardWindows, 0xA2, true),
        key_event(T::KInputDeviceKeyboardWindows, -1, false),
        key_event(T::KInputDeviceKeyboardApple, 0, true),
        key_event(T::KInputDeviceKeyboardApple, -1, false),
    ]);
    assert_eq!(reports, vec![
        vec![(EV_KEY, 29, 1), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 29, 2), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 29, 0), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 30, 1), (EV_SYN, SYN_REPORT, 0)],
        vec![(EV_KEY, 30, 0), (EV_SYN, SYN_REPORT, 0)],
    ]);
}

#[cfg(test)]
#[test]
fn unknown_input_device_is_not_a_reset() {
    let ev = InputDeviceEvent { r#type: 999, keycode: -1, ..Default::default() };
    assert!(!is_input_reset(&ev));
    assert!(is_input_reset(&InputDeviceEvent::default()));
}

#[cfg(test)]
#[test]
fn native_touch_hover_does_not_cancel_contact() {
    use crate::proto::ps_rpc::pico_connect::{MultiMotionPointer, TouchEvent};
    use std::os::fd::{FromRawFd, IntoRawFd};
    let (mut dev, _) = niri_test_device();
    let (tx, _rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.touch = Some(Touchscreen {
        file: unsafe { File::from_raw_fd(tx.into_raw_fd()) },
        down: false,
        id: 0,
        events: Vec::new(),
    });
    dev.touch_target = Some(("DP-1".into(), "Normal".into()));
    dev.handle_multi_motion(&MultiMotionEvent {
        display_id: "1".into(),
        action_masked: 0,
        pointer_count: 1,
        pointers: vec![MultiMotionPointer {
            tool_type: 1,
            x_norm: 0.4,
            y_norm: 0.5,
            ..Default::default()
        }],
        ..Default::default()
    });
    assert!(dev.touch.as_ref().unwrap().down);
    for (event_type, expected_down) in [
        (TouchEventType::KTouchEventTypeHover as i32, true),
        (TouchEventType::KTouchEventTypeUp as i32, false),
    ] {
        dev.handle_touch(&MultipleTouchEvent {
            display_id: "1".into(),
            events: vec![TouchEvent {
                timestamp: 1,
                event_type,
                pos_x: 0.4,
                pos_y: 0.5,
            }],
        });
        assert_eq!(dev.touch.as_ref().unwrap().down, expected_down);
    }
}


#[cfg(test)]
#[test]
fn controller_maps_are_independent_and_shared_key_releases_once() {
    use std::io::Read;
    use std::os::fd::{FromRawFd,IntoRawFd};
    let (mut dev,_)=niri_test_device();
    let (tx,mut rx)=std::os::unix::net::UnixStream::pair().unwrap();
    dev.file=Some(unsafe {File::from_raw_fd(tx.into_raw_fd())});
    let mut tuning=DesktopInputTuning::default();
    tuning.left_buttons[0]=30; // X -> A key
    tuning.right_buttons[0]=48; // A -> B key
    tuning.left_buttons[1]=57; // Y -> space
    tuning.right_buttons[1]=57; // B -> same space
    tuning.right_buttons[3]=0; // disabled trigger
    dev.apply_input_tuning(&tuning);
    let ev=|hand:SideType,state:u32,active:bool| ControllerButtonEvent {
        hand_side:hand as i32,state,active,..Default::default()
    };
    dev.handle_controller_button(&ev(SideType::KSideLeft,1|4,true),false);
    dev.handle_controller_button(&ev(SideType::KSideRight,1|4|64,true),false);
    assert_eq!(dev.controller_held[0][0],[30]);
    assert_eq!(dev.controller_held[1][0],[48]);
    assert_eq!(dev.controller_held[1][3],Vec::<u16>::new());
    dev.handle_controller_button(&ev(SideType::KSideLeft,0,false),false);
    assert_eq!(dev.controller_held[1][1],[57]);
    dev.release_buttons();
    assert!(dev.controller_held.iter().flatten().all(Vec::is_empty));
    drop(dev.file.take());
    let mut bytes=Vec::new();rx.read_to_end(&mut bytes).unwrap();
    let reports:Vec<_>=decode_reports(&bytes).filter(|(ty,code,_)|*ty==EV_KEY && [30,48,57].contains(code)).collect();
    for code in [30,48,57] {
        let actual:Vec<_>=reports.iter().filter(|(_,c,_)|*c==code).map(|(_,_,v)|*v).collect();
        assert_eq!(actual,vec![1,0]);
    }
}

#[cfg(test)]
#[test]
fn joystick_custom_curve_deadzone_and_hand_enable_are_effective() {
    let mut scroller=JoystickScroller::from_env();
    scroller.enabled=true;scroller.profiles[1].invert_scroll_y=false;scroller.profiles[1].scroll_speed=1.0;
    scroller.left_enabled=false;scroller.right_enabled=true;
    scroller.profiles[1].stick_deadzone=0.4;scroller.profiles[1].stick_curve=1.0;
    let now=Instant::now();
    scroller.update_hand(SideType::KSideLeft,true,1.0,0.0,now);
    scroller.update_hand(SideType::KSideRight,true,0.3,0.0,now);
    assert_eq!(scroller.pick_velocity(now),(0.0,0.0));
    scroller.update_hand(SideType::KSideRight,true,0.7,0.0,now);
    let (vx,vy)=scroller.pick_velocity(now);
    assert!((vx-JOYSTICK_MAX_RATE_TICKS_PER_SEC*0.5).abs()<1e-5);
    assert_eq!(vy,0.0);
}

#[cfg(test)]
#[test]
fn shared_keyboard_owner_survives_controller_back_and_headset_release() {
    use std::io::Read;
    use std::os::fd::{FromRawFd,IntoRawFd};
    let (mut dev,_)=niri_test_device();
    let (tx,mut rx)=std::os::unix::net::UnixStream::pair().unwrap();
    dev.file=Some(unsafe{File::from_raw_fd(tx.into_raw_fd())});
    let mut t=DesktopInputTuning::default();t.left_buttons[0]=1;dev.apply_input_tuning(&t);
    dev.set_back_button_key(Some(1));
    dev.headset_key(InputDeviceType::KInputDeviceKeyboardUInput, 1, true);
    dev.handle_controller_button(&ControllerButtonEvent{hand_side:SideType::KSideLeft as i32,state:1,active:true,..Default::default()},false);
    dev.handle_xr_shell_input_button(&XrShellInputButtonEvent{timestamp_ms:1,source_type:4,button_id:XR_SHELL_BUTTON_BACK,active:true});
    dev.release_headset_keys();assert!(dev.keyboard_owned(1));
    dev.handle_controller_button(&ControllerButtonEvent{hand_side:SideType::KSideLeft as i32,active:false,..Default::default()},false);
    assert!(dev.keyboard_owned(1));dev.set_back_button_key(None);assert!(!dev.keyboard_owned(1));
    drop(dev.file.take());let mut buf=Vec::new();rx.read_to_end(&mut buf).unwrap();
    let v:Vec<_>=decode_reports(&buf).filter(|(ty,c,_)|*ty==EV_KEY && *c==1).map(|(_,_,v)|v).collect();
    assert_eq!(v,vec![1,0]);
}

#[cfg(test)]
#[test]
fn custom_stick_points_drive_scroll_after_deadzone() {
    let t = DesktopInputTuning {
        shared: StickProfile { stick_points: vec![[0.75, 2.0], [0.5, 0.25], [0.5, 0.1], [0., 1.], [1., 0.], [f64::NAN, 0.]], ..Default::default() },
        ..Default::default()
    }.normalized();
    assert_eq!(t.shared.stick_points, [[0.5, 0.25], [0.75, 1.0]]);
    assert!((0.0..0.125).contains(&stick_response(0.25, 1.6, &t.shared.stick_points)));
    let (vx, vy, _) = joystick_scroll_velocity_with_norm(-0.625, 0.1, 1., false, 0.25, 1.6, &t.shared.stick_points);
    assert_eq!(vx, -0.25 * JOYSTICK_MAX_RATE_TICKS_PER_SEC);
    assert_eq!(vy, 0.);
}

#[cfg(test)]
#[test]
fn system_shortcuts_round_trip_and_emit_full_evdev_codes() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    let mut expected = Vec::new();
    for code in [224, 225, 244, 245, 227, 228, 229, 230, 152, 142, 140, 217,
                 0x24b, 0x24c, 0x24d, 0x212] {
        let mut tuning = DesktopInputTuning::default();
        tuning.set_binding(0, 0, &[code]);
        let json = serde_json::to_string(&tuning).unwrap();
        let saved: DesktopInputTuning = serde_json::from_str(&json).unwrap();
        assert_eq!(saved.binding(0, 0), [code]);
        dev.apply_input_tuning(&saved);
        for active in [true, false] {
            dev.handle_controller_button(&ControllerButtonEvent {
                hand_side: SideType::KSideLeft as i32, state: 1, active, ..Default::default()
            }, false);
            expected.push((code, i32::from(active)));
        }
    }
    drop(dev.file.take());
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    let events: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
        .map(|(_, code, value)| (code, value)).collect();
    assert_eq!(events, expected);
    assert!(!valid_button_binding(0x24e));
}

#[cfg(test)]
#[test]
fn controller_chord_orders_and_shares_keyboard_and_mouse_actions() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    dev.pointer = Box::new(UinputPointer::default());
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    let mut t = DesktopInputTuning::default();
    t.set_binding(0, 0, &[BTN_LEFT, 46, 29, 29, BTN_LEFT]);
    t.set_binding(1, 0, &[29, BTN_LEFT]);
    let t: DesktopInputTuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    dev.apply_input_tuning(&t);
    let mut send = |hand: SideType, active: bool| {
        dev.handle_controller_button(&ControllerButtonEvent {
            hand_side: hand as i32, state: 1, active, ..Default::default()
        }, false);
    };
    send(SideType::KSideLeft, true);
    send(SideType::KSideLeft, true);
    send(SideType::KSideRight, true);
    send(SideType::KSideLeft, false);
    send(SideType::KSideRight, false);
    drop(dev.file.take());
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    let keys: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
        .map(|(_, code, value)| (code, value)).collect();
    assert_eq!(keys, [(29,1), (46,1), (BTN_LEFT,1), (46,0), (BTN_LEFT,0), (29,0)]);
}

#[cfg(test)]
#[test]
fn smooth_curve_passes_knots_without_overshoot_or_corners() {
    let knots = [[0.1, 0.02], [0.5, 0.8], [0.65, 0.4], [0.8, 0.4]];
    let f = |x| stick_response(x, 1.6, &knots);
    let mut prev = [0., 0.];
    for [x,y] in knots.into_iter().chain([[1.,1.]]) {
        assert!((f(x) - y).abs() < 1e-9);
        if x < 1. {
            let h = 1e-6;
            assert!(((f(x+h) - 2.*y + f(x-h))/h).abs() < 0.001);
        }
        for step in 0..=100 {
            let value = f(prev[0] + (x-prev[0])*step as f64/100.);
            assert!(value >= y.min(prev[1])-1e-9 && value <= y.max(prev[1])+1e-9);
        }
        prev = [x,y];
    }
}

#[cfg(test)]
#[test]
fn stick_flick_taps_on_fast_return_only() {
    let base = Instant::now();
    let time = |ms| FlickTime { received: base + Duration::from_millis(ms), source_ms: 0 };
    for (dir, (x, y)) in [(0., 1.), (0., -1.), (-1., 0.), (1., 0.)].into_iter().enumerate() {
        let mut f = StickFlick { enabled: true, ..Default::default() };
        assert_eq!(f.sample(true, x, y, time(0)), None); // no neutral baseline
        assert_eq!(f.sample(true, 0., 0., time(10)), None);
        assert_eq!(f.sample(true, x * 0.40, y * 0.40, time(3000)), None);
        assert_eq!(f.sample(true, x, y, time(3060)), None);
        assert_eq!(f.sample(true, x * 0.40, y * 0.40, time(3100)), None);
        assert_eq!(f.sample(true, 0.1, 0.1, time(3150)), Some(STICK_FIRST + dir));
        assert_eq!(f.sample(true, -x, -y, time(3160)), None); // spring bounce
        assert_eq!(f.sample(true, 0., 0., time(3180)), None);
        assert_eq!(f.sample(true, x, y, time(3250)), None);
        assert_eq!(f.sample(true, 0., 0., time(3320)), Some(STICK_FIRST + dir));
    }
}

#[cfg(test)]
#[test]
fn stick_flick_rejects_slow_push_hold_jitter_and_invalid_paths() {
    let base = Instant::now();
    let time = |ms| FlickTime { received: base + Duration::from_millis(ms), source_ms: 0 };
    let mut f = StickFlick { enabled: true, ..Default::default() };
    for (delay, peak_x, peak_y, return_x, return_y, end_ms) in [
        (510, 1., 0., 0.6, 0., 550),  // slow outbound
        (40, 1., 0., 0.6, 0., 510),   // held
        (40, 0.89, 0., 0.6, 0., 115), // below threshold
        (40, 0.91, 0.9, 0.6, 0., 115), // diagonal
        (40, 1., 0., 0., 0.75, 115), // crossed into another direction
        (40, 1., 0., f32::NAN, 0., 115),
    ] {
        assert_eq!(f.sample(true, 0., 0., time(0)), None);
        assert_eq!(f.sample(true, 0.35, 0., time(10)), None);
        assert_eq!(f.sample(true, peak_x, peak_y, time(delay)), None);
        assert_eq!(f.sample(true, return_x, return_y, time(delay + 20)), None);
        assert_eq!(f.sample(true, 0., 0., time(end_ms)), None);
    }
    assert_eq!(f.sample(true, 1., 0., time(200)), None);
    assert_eq!(f.sample(false, 0., 0., time(210)), None);
    assert_eq!(f.sample(true, 0., 0., time(220)), None);
    let batch = |source_ms| FlickTime { received: base, source_ms };
    assert_eq!(f.sample(true, 0.4, 0., batch(1000)), None);
    assert_eq!(f.sample(true, 1., 0., batch(1300)), None);
    assert_eq!(f.sample(true, 0., 0., batch(1530)), None);
}

#[cfg(test)]
#[test]
fn stick_flicks_are_independent_taps_and_never_hold_a_key() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    let mut t: DesktopInputTuning = serde_json::from_str(r#"{"scroll_speed":2.0}"#).unwrap();
    assert_eq!(t.stick_flick, [false; 2]);
    for (dir, code) in [103, 108, 105, 106].into_iter().enumerate() {
        assert_eq!(t.binding(0, STICK_FIRST + dir), [code]);
    }
    t.stick_flick = [true, true];
    t.set_binding(1, STICK_FIRST + 3, &[46, 29]);
    t.set_binding(1, STICK_FIRST + 1, &[0]);
    t.set_binding(0, STICK_CLICK, &[29]);
    let saved: DesktopInputTuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    dev.apply_input_tuning(&saved);
    let ev = |hand: SideType, x, y, state| ControllerButtonEvent {
        hand_side: hand as i32, joystick_x: x, joystick_y: y, state, active: true, ..Default::default()
    };
    for hand in [SideType::KSideLeft, SideType::KSideRight] {
        dev.handle_controller_button(&ev(hand, 0., 0., 0), false);
    }
    let up = ev(SideType::KSideLeft, 0., 1., 1 << 5);
    dev.handle_controller_button(&up, true); // legacy scroll does not affect +Y up, click holds Ctrl
    dev.handle_controller_button(&up, true);
    dev.handle_controller_button(&ev(SideType::KSideRight, 1., 0., 0), false);
    dev.handle_controller_button(&ev(SideType::KSideLeft, 0., 0., 1 << 5), true);
    dev.handle_controller_button(&ev(SideType::KSideRight, 0., 0., 0), false);
    dev.handle_controller_button(&ev(SideType::KSideRight, 0., -1., 0), false);
    assert_eq!(dev.joystick.pick_velocity(Instant::now()), (0., 0.));
    assert!(dev.controller_held.iter().all(|hand| hand[STICK_FIRST..].iter().all(Vec::is_empty)));
    assert!(dev.joystick_scroll_active()); // click watchdog runs without scrolling
    dev.expire_stick_clicks(Instant::now() + JOYSTICK_STALE_TIMEOUT);
    dev.handle_controller_button(&up, true); // stale held click must not fire twice
    assert!(!dev.joystick_scroll_active());
    dev.handle_controller_button(&ev(SideType::KSideLeft, 0., 0., 0), false);
    dev.handle_controller_button(&ev(SideType::KSideLeft, 0., 0., 1 << 5), false);
    dev.reset_joystick_scroll(); // desktop -> VR
    assert!(dev.controller_held.iter().flatten().all(Vec::is_empty));
    drop(dev.file.take());
    let mut bytes = Vec::new();
    rx.read_to_end(&mut bytes).unwrap();
    let keys: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
        .map(|(_, code, value)| (code, value)).collect();
    assert_eq!(keys, [(29,1), (103,1), (103,0), (46,1), (46,0), (29,0), (29,1), (29,0)]);
}

#[cfg(test)]
#[test]
fn stick_flick_preserves_other_hand_scrolling_and_releases_click_on_rebind() {
    let (mut dev, _) = niri_test_device();
    let mut tuning = DesktopInputTuning { stick_flick: [true, false], ..Default::default() };
    tuning.set_binding(0, STICK_CLICK, &[57]);
    dev.apply_input_tuning(&tuning);
    let mut ev = ControllerButtonEvent {
        hand_side: SideType::KSideLeft as i32, joystick_x: 1., active: true, state: 1 << 5,
        ..Default::default()
    };
    dev.handle_controller_button(&ev, false);
    assert_eq!(dev.joystick.pick_velocity(Instant::now()), (0., 0.));
    assert!(dev.keyboard_owned(57));
    ev.hand_side = SideType::KSideRight as i32;
    ev.state = 0;
    dev.handle_controller_button(&ev, false);
    assert!(dev.joystick.pick_velocity(Instant::now()).0 > 0.);
    dev.apply_input_tuning(&DesktopInputTuning::default());
    assert!(!dev.keyboard_owned(57));
}

#[cfg(test)]
#[test]
fn stick_flick_stage_limits_and_source_order() {
    let base = Instant::now();
    let trace = |limit, stamps: [i64; 4]| {
        let mut f = StickFlick { enabled: true, limits: limit, ..Default::default() };
        let mut result = None;
        for (source_ms, x) in stamps.into_iter().zip([0., 0.90, 0.5, 0.]) {
            result = f.sample(true, x, 0., FlickTime { received: base, source_ms });
        }
        result
    };
    assert_eq!(DesktopInputTuning::default().stick_flick_limits_ms, [220, 280]);
    assert_eq!(trace(None, [10, 230, 450, 510]), Some(STICK_FIRST + 3));
    assert_eq!(trace(None, [10, 30, 450, 511]), None);
    assert_eq!(trace(Some([20, 630]), [10, 30, 450, 660]), Some(STICK_FIRST + 3));
    assert_eq!(trace(Some([20, 180]), [10, 30, 50, 211]), None);
    for stamps in [[10, 30, 70, 60], [10, 2100, 2150, 2200], [10; 4], [10, 50, 60, -1],
                   [i64::MAX - 3, i64::MAX - 2, i64::MAX, i64::MIN]] {
        assert_eq!(trace(None, stamps), None);
    }
}

#[cfg(test)]
#[test]
fn stick_flick_axes_both_hands_independent_of_scroll_protocol() {
    use std::io::Read;
    for hand in [SideType::KSideLeft, SideType::KSideRight] {
        for (raw, legacy, key) in [
            ((1., 0.), (0., -1.), 106), ((-1., 0.), (0., 1.), 105),
            ((0., 1.), (-1., 0.), 103), ((0., -1.), (1., 0.), 108),
        ] {
            for (old_axes, (x, y)) in [(false, raw), (true, legacy)] {
                let (mut dev, mut capture) = emulated_input();
                dev.apply_input_tuning(&DesktopInputTuning {
                    stick_flick: [true; 2], stick_flick_legacy_axes: old_axes, ..Default::default()
                });
                for (timestamp_ms, scale) in [(1, 0.), (210, 0.99), (490, 0.), (500, 0.)] {
                    dev.handle_controller_button(&ControllerButtonEvent {
                        hand_side: hand as i32, active: true, joystick_x: x * scale,
                        joystick_y: y * scale, timestamp_ms, ..Default::default()
                    }, true);
                }
                drop(dev);
                let mut buf = Vec::new();
                capture.read_to_end(&mut buf).unwrap();
                let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == EV_KEY).collect();
                assert_eq!(keys, [(EV_KEY, key, 1), (EV_KEY, key, 0)]);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn stick_flick_migrates_single_window_once() {
    for (total, expected) in [(100, [44, 56]), (500, [220, 280]), (801, [352, 449])] {
        let old = serde_json::json!({"stick_flick_ms":total,"stick_flick":[true,false]});
        let tuning: DesktopInputTuning = serde_json::from_value(old).unwrap();
        assert_eq!(tuning.stick_flick_limits_ms, expected);
        let saved = serde_json::to_value(&tuning).unwrap();
        assert!(saved.get("stick_flick_ms").is_none());
        assert_eq!(serde_json::from_value::<DesktopInputTuning>(saved).unwrap(), tuning);
    }
}

#[cfg(test)]
#[test]
fn stick_flick_timeout_restores_live_scroll_until_neutral_for_either_stage() {
    use std::io::Read;
    for hand in [SideType::KSideLeft, SideType::KSideRight] {
        for (peak, late) in [(221, 222), (100, 381)] {
            let (mut dev, mut capture) = emulated_input();
            let tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
            dev.apply_input_tuning(&tuning);
            for (ms, joystick_x, scroll) in [
                (0, 0., false), (50, 0.6, false), (peak, 1., peak > 220),
                (late, 1., true), (late + 5, 0.75, true), (late + 10, 0., false),
                (late + 100, 1., false), (late + 190, 0., false),
            ] {
                dev.handle_controller_button(&ControllerButtonEvent {
                    hand_side: hand as i32, active: true, joystick_x,
                    timestamp_ms: ms + 1, ..Default::default()
                }, false);
                assert_eq!(dev.joystick.pick_velocity(Instant::now()).0 > 0., scroll, "at {ms} ms");
                dev.tick_joystick_scroll();
            }
            drop(dev);
            let mut buf = Vec::new();
            capture.read_to_end(&mut buf).unwrap();
            let keys: Vec<_> = decode_reports(&buf).filter(|e| e.0 == EV_KEY).collect();
            // Only the second, successful gesture emits a key.
            assert_eq!(keys, [(EV_KEY, 106, 1), (EV_KEY, 106, 0)]);
        }
    }
}

#[cfg(test)]
#[test]
fn stick_flick_calibration_measures_both_stages_without_taps_or_scroll() {
    use std::io::Read;
    for (side, hand) in [SideType::KSideLeft, SideType::KSideRight].into_iter().enumerate() {
        let (mut dev, mut capture) = emulated_input();
        let tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
        let cal = FlickCalibration::new(side);
        dev.configure_desktop_input(Some(&tuning), None, Some(cal.clone()));
        for (timestamp_ms, joystick_x) in [(1, 0.), (401, 0.91), (600, 1.), (951, 0.)] {
            dev.handle_controller_button(&ControllerButtonEvent {
                hand_side: hand as i32, active: true, joystick_x, timestamp_ms, ..Default::default()
            }, false);
            assert_eq!(dev.joystick.pick_velocity(Instant::now()), (0., 0.));
        }
        assert_eq!(cal.measured_ms(), Some([400, 550]));
        assert_eq!(cal.suggested_ms(), Some([425, 575]));
        drop(dev);
        let mut buf = Vec::new();
        capture.read_to_end(&mut buf).unwrap();
        assert!(!decode_reports(&buf).any(|e| e.0 == EV_KEY));
    }
}

#[cfg(test)]
#[test]
fn hot_edit_preserves_other_hand_flick_and_click_until_report_timeout() {
    use std::io::Read;
    for (side, hand) in [SideType::KSideLeft, SideType::KSideRight].into_iter().enumerate() {
        let (mut dev, mut capture) = emulated_input();
        let mut t = DesktopInputTuning { split_sticks: true, stick_flick: [true; 2], ..Default::default() };
        t.set_binding(side, STICK_CLICK, &[29]);
        dev.configure_desktop_input(Some(&t), None, None);
        let report = |timestamp_ms, joystick_x| ControllerButtonEvent {
            hand_side: hand as i32, active: true, state: CONTROLLER_BUTTON_MASKS[STICK_CLICK],
            joystick_x, timestamp_ms, ..Default::default()
        };
        dev.handle_controller_button(&report(1, 0.), false);
        dev.handle_controller_button(&report(75, 1.), false);
        let sample = [dev.joystick.left, dev.joystick.right][side];
        assert!(sample.is_some());
        t.profile_mut(1-side).scroll_speed = 3.;
        t.stick_flick[1-side] = false;
        dev.configure_desktop_input(Some(&t), None, None);
        dev.tick_joystick_scroll();
        assert_eq!([dev.joystick.left, dev.joystick.right][side], sample);
        assert_eq!(dev.controller_held[side][STICK_CLICK], [29]);
        dev.handle_controller_button(&report(160, 0.), false);
        t.profile_mut(side).scroll_speed = 4.;
        dev.configure_desktop_input(Some(&t), None, None);
        dev.tick_joystick_scroll();
        assert_eq!(dev.controller_held[side][STICK_CLICK], [29]);
        dev.expire_stick_clicks(Instant::now() + JOYSTICK_STALE_TIMEOUT);
        drop(dev);
        let mut bytes = Vec::new();
        capture.read_to_end(&mut bytes).unwrap();
        let keys: Vec<_> = decode_reports(&bytes).filter(|(ty, _, _)| *ty == EV_KEY)
            .map(|(_, code, value)| (code, value)).collect();
        assert_eq!(keys, [(29,1), (106,1), (106,0), (29,0)]);
    }
}

#[test]
fn independent_profiles_preserve_legacy_and_arbitrate_after_deadzone() {
    let mut t: DesktopInputTuning = serde_json::from_str(r#"{"scroll_speed":2.5,"scroll_enabled":false}"#).unwrap();
    assert_eq!(t.profile(1).scroll_speed, 2.5);
    t.toggle_scroll(1);
    assert!(!t.left_stick_enabled && t.right_stick_enabled);
    t.split_sticks = true;
    t.profile_mut(0).stick_deadzone = 0.8;
    t.profile_mut(1).stick_points = vec![[0.5, 0.3]];
    t.profile_mut(1).scroll_speed = 4.;
    let mut t: DesktopInputTuning = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    assert!(t.profile(0).stick_points.is_empty());
    let mut j = JoystickScroller::from_env();
    j.enabled = true;
    j.profiles = std::array::from_fn(|i| t.profile(i).clone());
    let now = Instant::now();
    j.update_hand(SideType::KSideLeft, true, 0.7, 0., now);
    j.update_hand(SideType::KSideRight, true, 0.6, 0., now);
    assert_eq!(j.pick_velocity_with_norm(now).unwrap().0, 1);
    t.split_sticks = false;
    assert_eq!(t.profile(1).scroll_speed, 2.5);
    t.split_sticks = true;
    assert_eq!(t.profile(1).scroll_speed, 4.);
}

#[cfg(test)]
#[test]
fn controller_shortcuts_back_and_flicks_aim_once_at_latest_hover() {
    let (mut dev, ops) = niri_test_device();
    let mut tuning = DesktopInputTuning { stick_flick: [true; 2], ..Default::default() };
    tuning.set_binding(0, 0, &[29, 46, BTN_LEFT]);
    tuning.set_binding(1, 0, &[46]);
    dev.apply_input_tuning(&tuning);
    for id in ["1", "2"] {
        dev.handle_motion(&MotionEvent {
            display_id: id.into(), action_event: 7, normalized_x: 0.25,
            normalized_y: 0.5, ..Default::default()
        });
    }
    let (x, y, w, h) = dev.mapped_aim("2", 0.25, 0.5).unwrap();
    let movement = PointerOp::Absolute(x, y, w, h);
    assert!(ops.lock().unwrap().is_empty());
    use SideType::{KSideLeft as L, KSideRight as R};
    for (hand, active) in [(L, true), (L, true), (R, true), (L, false), (R, false)] {
        dev.handle_controller_button(&ControllerButtonEvent {
            hand_side: hand as i32, state: 1, active, ..Default::default()
        }, false);
    }
    assert_eq!(*ops.lock().unwrap(), [movement.clone()]);
    for active in [true, true, false] {
        dev.handle_xr_shell_input_button(&XrShellInputButtonEvent {
            source_type: 4, button_id: XR_SHELL_BUTTON_BACK, active, ..Default::default()
        });
    }
    assert_eq!(ops.lock().unwrap().len(), 2);
    for hand in [L, R] {
        for (timestamp_ms, joystick_x) in [(1, 0.), (80, 0.99), (160, 0.)] {
            dev.handle_controller_button(&ControllerButtonEvent {
                hand_side: hand as i32, active: true, timestamp_ms, joystick_x,
                ..Default::default()
            }, true);
        }
    }
    assert_eq!(*ops.lock().unwrap(), vec![movement; 4]);
}

#[cfg(test)]
#[test]
fn keyboard_commits_pointer_before_key_not_repeat_modifier_release_or_retired_output() {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    let (mut dev, _) = niri_test_device();
    let (tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
    dev.file = Some(File::from(OwnedFd::from(tx)));
    dev.pointer = Box::new(UinputPointer::default());
    dev.handle_motion(&MotionEvent {
        display_id: "2".into(), action_event: 7, normalized_x: 0.5,
        normalized_y: 0.25, ..Default::default()
    });
    let key = |code, down| key_event(InputDeviceType::KInputDeviceKeyboardWindows, code, down);
    for ev in [key(0xA0, true), key(65, true), key(65, true), key(65, false), key(0xA0, false)] {
        dev.handle_input_device(&ev);
    }
    dev.outputs.remove("2");
    dev.handle_input_device(&key(66, true));
    dev.handle_input_device(&key(66, false));
    drop(dev);
    let mut bytes = vec![];
    rx.read_to_end(&mut bytes).unwrap();
    let reports: Vec<_> = decode_reports(&bytes).collect();
    let events: Vec<_> = reports.iter().filter(|e| e.0 != EV_SYN).copied().collect();
    assert_eq!(events[0], (EV_KEY, 42, 1));
    assert_eq!((events[1].0, events[2].0), (EV_ABS, EV_ABS));
    assert_eq!(reports[4], (EV_SYN, SYN_REPORT, 0));
    assert_eq!(&events[3..], &[
        (EV_KEY, 30, 1), (EV_KEY, 30, 2), (EV_KEY, 30, 0), (EV_KEY, 42, 0),
        (EV_KEY, 48, 1), (EV_KEY, 48, 0),
    ]);
}

#[cfg(test)]
#[test]
fn mixed_shortcut_orders_modifier_pointer_letter_and_button_on_both_backends() {
    use std::io::{ErrorKind, Read};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let syn = (EV_SYN, SYN_REPORT, 0);
    for native in [false, true] {
        let (mut dev, _) = niri_test_device();
        let (tx, mut rx) = UnixStream::pair().unwrap();
        dev.file = Some(File::from(OwnedFd::from(tx)));
        let (x, y, w, h) = dev.mapped_aim("2", 0.5, 0.75).unwrap();
        if native {
            // Observe the keyboard socket at the actual native frame and
            // button callbacks, rather than only checking final event counts.
            struct Probe {
                reader: UnixStream,
                moved: bool,
                framed: bool,
                target: (u32, u32, u32, u32),
            }
            impl Probe {
                fn expect_report(&mut self, code: u16) {
                    let mut buf = [0; 2 * std::mem::size_of::<InputEvent>()];
                    self.reader.read_exact(&mut buf).unwrap();
                    assert_eq!(decode_reports(&buf).collect::<Vec<_>>(), [
                        (EV_KEY, code, 1), (EV_SYN, SYN_REPORT, 0),
                    ]);
                }
            }
            impl PointerBackend for Probe {
                fn native(&self) -> bool { true }
                fn absolute_norm(&mut self, _: &mut Vec<InputEvent>, _: f32, _: f32) { unreachable!() }
                fn relative(&mut self, _: &mut Vec<InputEvent>, _: f64, _: f64) { unreachable!() }
                fn scroll(&mut self, _: &mut Vec<InputEvent>, _: bool, _: f64, _: bool) { unreachable!() }
                fn absolute(&mut self, _: &mut Vec<InputEvent>, x: u32, y: u32, w: u32, h: u32) {
                    assert_eq!((x, y, w, h), self.target);
                    assert!(!self.moved);
                    self.expect_report(29);
                    self.moved = true;
                }
                fn frame(&mut self) {
                    if self.moved && !self.framed {
                        assert_eq!(self.reader.read(&mut [0]).unwrap_err().kind(), ErrorKind::WouldBlock);
                        self.framed = true;
                    }
                }
                fn button(&mut self, _: &mut Vec<InputEvent>, code: u16, down: bool) {
                    assert!(self.framed);
                    assert_eq!((code, down), (BTN_LEFT, true));
                    self.expect_report(46);
                }
            }
            rx.set_nonblocking(true).unwrap();
            dev.pointer = Box::new(Probe {
                reader: rx.try_clone().unwrap(), target: (x, y, w, h), moved: false, framed: false,
            });
        } else {
            dev.pointer = Box::new(UinputPointer::default());
        }
        let mut tuning = DesktopInputTuning::default();
        tuning.set_binding(0, 0, &[BTN_LEFT, 46, 29]);
        dev.apply_input_tuning(&tuning);
        dev.handle_motion(&MotionEvent {
            display_id: "2".into(), action_event: 7, normalized_x: 0.5,
            normalized_y: 0.75, ..Default::default()
        });
        dev.handle_controller_button(&ControllerButtonEvent {
            hand_side: SideType::KSideLeft as i32, active: true, state: CONTROLLER_BUTTON_MASKS[0],
            ..Default::default()
        }, false);
        assert_eq!(dev.pointer_buttons, 1);
        drop(dev);
        let mut buf = Vec::new();
        rx.read_to_end(&mut buf).unwrap();
        if native {
            assert!(buf.is_empty(), "expected exactly the reports read by the probe");
        } else {
            let norm = |p: u32, extent: u32| (p as f32 / extent as f32 * ABS_MAX as f32) as i32;
            assert_eq!(decode_reports(&buf).collect::<Vec<_>>(), [
                (EV_KEY, 29, 1), syn,
                (EV_ABS, ABS_X, norm(x, w)), (EV_ABS, ABS_Y, norm(y, h)), syn,
                (EV_KEY, 46, 1), syn, (EV_KEY, BTN_LEFT, 1), syn,
            ]);
        }
    }
}

#[cfg(test)]
#[test]
fn keyboard_respects_mouse_drag_and_forgets_cancelled_or_rescaled_rays() {
    let (mut dev, ops) = niri_test_device();
    let hover = MotionEvent {
        display_id: "1".into(), action_event: 7, normalized_x: 0.25,
        normalized_y: 0.6, ..Default::default()
    };
    let tap = |dev: &mut VirtualInputDevice| {
        for down in [true, false] {
            dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceKeyboardUInput, 30, down));
            assert_eq!(dev.keyboard_owned(30), down);
        }
    };
    dev.handle_motion(&hover);
    for (btn, down) in [(1, true), (2, true), (1, false), (2, false)] {
        dev.handle_input_device(&key_event(InputDeviceType::KInputDeviceMouse, btn, down));
        tap(&mut dev);
        assert_eq!(ops.lock().unwrap().len(), usize::from(btn == 2 && !down));
    }
    dev.set_controller_binding(0, 0, true); // native X maps to right button
    ops.lock().unwrap().clear();
    tap(&mut dev);
    assert!(ops.lock().unwrap().is_empty());
    dev.release_buttons();
    tap(&mut dev);
    assert!(ops.lock().unwrap().is_empty());
    dev.handle_motion(&hover);
    dev.set_display_stream_x_scale("1", 1200, 16);
    tap(&mut dev);
    assert!(ops.lock().unwrap().is_empty());
    dev.handle_motion(&hover);
    dev.rects.get_mut("DP-1").unwrap().x = -250;
    dev.bounds = LayoutBounds::from_rects(&dev.rects);
    let (x, y, w, h) = dev.mapped_aim("1", dev.unpad_x("1", 0.25), 0.6).unwrap();
    tap(&mut dev);
    assert_eq!(*ops.lock().unwrap(), [PointerOp::Absolute(x, y, w, h)]);
    dev.set_cursor_policy(CursorPolicy::Always);
    tap(&mut dev);
    assert_eq!(ops.lock().unwrap().len(), 1);
}
