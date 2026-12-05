//! Linux `/dev/uinput` virtual mouse & keyboard input injector.
//!
//! Translates PICO Connect desktop input events (`MotionEvent`, `MultiMotionEvent`,
//! `MultipleTouchEvent`, `InputDeviceEvent`) into Linux kernel evdev events so pointer
//! clicks, scrolling, and keyboard typing work on both Wayland (KDE Plasma) and X11!

use super::{
    display::LogicalMonitorRect,
    pointer::{LayoutBounds, Pointer, point_with_bounds},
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
        MultiMotionEvent, MultipleTouchEvent, TouchEventType,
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

const ABS_MAX: i32 = 32767;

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
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

/// Borrow the report as the kernel ABI bytes, without allocating or copying.
fn encode_report(events: &[InputEvent]) -> &[u8] {
    const _: () = assert!(std::mem::size_of::<InputEvent>()
        == std::mem::size_of::<libc::time_t>() + std::mem::size_of::<libc::suseconds_t>() + 8);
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
    fn open() -> std::io::Result<Self> {
        let file = OpenOptions::new().write(true).open("/dev/uinput")?;
        let fd = file.as_raw_fd();
        let check = |rc| if rc < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) };
        unsafe {
            check(libc::ioctl(fd, 0x4004_556e_u64, 1))?; // UI_SET_PROPBIT, INPUT_PROP_DIRECT
            for kind in [EV_KEY, EV_ABS] {
                check(libc::ioctl(fd, UI_SET_EVBIT, i32::from(kind)))?;
            }
            check(libc::ioctl(fd, UI_SET_KEYBIT, 0x14a))?; // BTN_TOUCH
            for (code, maximum) in [(ABS_X, ABS_MAX), (ABS_Y, ABS_MAX),
                (0x2f, 0), (0x35, ABS_MAX), (0x36, ABS_MAX), (0x39, 65535)] {
                let abs = UinputAbsSetup { code, absinfo: InputAbsinfo {
                    value: 0, minimum: 0, maximum, fuzz: 0, flat: 0, resolution: 0,
                }};
                check(libc::ioctl(fd, UI_SET_ABSBIT, i32::from(code)))?;
                check(libc::ioctl(fd, UI_ABS_SETUP, &abs))?;
            }
            let mut name = [0; 80];
            let label = b"PICO Connect Touchscreen";
            name[..label.len()].copy_from_slice(label);
            check(libc::ioctl(fd, UI_DEV_SETUP, &UinputSetup {
                id: InputId { bustype: 3, vendor: 0x2d40, product: 2, version: 1 },
                name, ff_effects_max: 0,
            }))?;
            check(libc::ioctl(fd, UI_DEV_CREATE))?;
        }
        Ok(Self { file, down: false, id: 0, events: Vec::with_capacity(7) })
    }

    fn report(&mut self, action: i32, xy: Option<(f32, f32)>) {
        self.events.clear();
        let mut push = |type_, code, value| self.events.push(InputEvent {
            tv_sec: 0, tv_usec: 0, type_, code, value,
        });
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
            warn!("touch report failed: {e}");
        }
    }
}

fn panel_position(transform: &str, x: f32, y: f32) -> Option<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() { return None; }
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
    Some((if axis == 10 { REL_HWHEEL } else { REL_WHEEL }, value.clamp(-120, 120)))
}

fn motion_scroll_ticks(value: i32) -> f64 {
    if value.abs() <= 12 {
        f64::from(value)
    } else {
        (f64::from(value) / 120.0).clamp(-12.0, 12.0)
    }
}

const JOYSTICK_DEADZONE: f64 = 0.20;
const JOYSTICK_DOMINANT_THRESHOLD: f64 = 0.40;
const JOYSTICK_CROSS_SUPPRESS: f64 = 0.35;
const JOYSTICK_MAX_RATE_TICKS_PER_SEC: f64 = 18.0;
const JOYSTICK_STALE_TIMEOUT: Duration = Duration::from_millis(300);
const NATIVE_SCROLL_SUPPRESS: Duration = Duration::from_millis(500);
const HOVER_AIM_MAX_AGE: Duration = Duration::from_secs(2);

fn map_joystick_axes(jx: f32, jy: f32, swapped_legacy: bool) -> (f32, f32) {
    if swapped_legacy {
        (-jy, -jx)
    } else {
        (jx, jy)
    }
}

fn joystick_scroll_velocity(x: f32, y: f32, speed: f64, invert_y: bool) -> (f64, f64) {
    let mut ax = if x.is_finite() { f64::from(x) } else { 0.0 };
    let mut ay = if y.is_finite() { f64::from(y) } else { 0.0 };
    if ay.abs() > JOYSTICK_DOMINANT_THRESHOLD && ax.abs() < JOYSTICK_CROSS_SUPPRESS {
        ax = 0.0;
    } else if ax.abs() > JOYSTICK_DOMINANT_THRESHOLD && ay.abs() < JOYSTICK_CROSS_SUPPRESS {
        ay = 0.0;
    }
    let curve = |v: f64| -> f64 {
        let mag = v.abs();
        if mag <= JOYSTICK_DEADZONE {
            0.0
        } else {
            let norm = ((mag - JOYSTICK_DEADZONE) / (1.0 - JOYSTICK_DEADZONE)).clamp(0.0, 1.0);
            v.signum() * norm.powf(1.6) * JOYSTICK_MAX_RATE_TICKS_PER_SEC * speed
        }
    };
    let vx = curve(ax);
    let mut vy = curve(ay);
    if invert_y {
        vy = -vy;
    }
    (vx, vy)
}

fn parse_joystick_invert(val: Option<&str>) -> bool {
    val != Some("0")
}

struct JoystickScroller {
    enabled: bool,
    speed: f64,
    invert_y: bool,
    swap_axes_override: Option<bool>,
    left: Option<(f32, f32, Instant)>,
    right: Option<(f32, f32, Instant)>,
    last_tick: Option<Instant>,
    last_native_scroll: Option<Instant>,
    scrolling: bool,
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
        let invert_y =
            parse_joystick_invert(std::env::var("PICO_JOYSTICK_SCROLL_INVERT").ok().as_deref());
        let swap_axes_override = match std::env::var("PICO_JOYSTICK_SWAP_AXES").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        };
        Self {
            enabled,
            speed,
            invert_y,
            swap_axes_override,
            left: None,
            right: None,
            last_tick: None,
            last_native_scroll: None,
            scrolling: false,
        }
    }

    fn note_native_scroll(&mut self, now: Instant) {
        self.last_native_scroll = Some(now);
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

    fn pick_velocity(&self, now: Instant) -> (f64, f64) {
        if !self.enabled {
            return (0.0, 0.0);
        }
        if self
            .last_native_scroll
            .is_some_and(|t| now.saturating_duration_since(t) < NATIVE_SCROLL_SUPPRESS)
        {
            return (0.0, 0.0);
        }
        let fresh = |slot: Option<(f32, f32, Instant)>| {
            slot.filter(|&(_, _, ts)| now.saturating_duration_since(ts) < JOYSTICK_STALE_TIMEOUT)
                .map(|(x, y, _)| (x, y))
        };
        let best = match (fresh(self.left), fresh(self.right)) {
            (Some((lx, ly)), Some((rx, ry))) => {
                if rx * rx + ry * ry > lx * lx + ly * ly {
                    Some((rx, ry))
                } else {
                    Some((lx, ly))
                }
            }
            (l, r) => l.or(r),
        };
        match best {
            Some((x, y)) => joystick_scroll_velocity(x, y, self.speed, self.invert_y),
            None => (0.0, 0.0),
        }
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

    fn clear_sticks(&mut self) {
        self.left = None;
        self.right = None;
        self.last_tick = None;
    }
}

pub struct VirtualInputDevice {
    file: Option<File>,
    pointer: Option<Pointer>,
    outputs: HashMap<String, String>,
    rects: HashMap<String, LogicalMonitorRect>,
    bounds: Option<LayoutBounds>,
    passive_hover: bool,
    last_hover: Option<(String, f32, f32, Instant)>,
    last_hover_aimed: bool,
    scroll_rem_x: f64,
    scroll_rem_y: f64,
    joystick: JoystickScroller,
    last_scroll_log: Option<(Instant, u8, i32, i32)>,
    touch: Option<Touchscreen>,
    touch_target: Option<(String, String)>,
    /// Coalesce all events of one input report into a single uinput write.
    /// A click otherwise costs one write for the button, one per axis and one
    /// for SYN_REPORT, adding avoidable syscall latency to the control path.
    pending: Vec<InputEvent>,
}

impl VirtualInputDevice {
    pub fn try_open() -> Self {
        let pointer = if super::niri::active() {
            Pointer::open()
                .map_err(|e| warn!("niri virtual pointer unavailable: {e}"))
                .ok()
        } else {
            None
        };
        let file = Self::create_uinput(pointer.is_none())
            .map_err(|e| warn!("uinput unavailable: {e}"))
            .ok();
        if pointer.is_some() {
            info!("desktop mouse uses niri Wayland virtual pointer");
        }
        Self {
            file,
            pointer,
            outputs: HashMap::new(),
            rects: HashMap::new(),
            bounds: None,
            passive_hover: !super::niri::active()
                || std::env::var("PICO_POINTER_HOVER").as_deref() == Ok("1"),
            last_hover: None,
            last_hover_aimed: false,
            scroll_rem_x: 0.0,
            scroll_rem_y: 0.0,
            joystick: JoystickScroller::from_env(),
            last_scroll_log: None,
            pending: Vec::with_capacity(8),
            touch: (super::niri::active() && std::env::var_os("PICO_TOUCH_OUTPUT").is_some())
                .then(|| Touchscreen::open().map_err(|e| warn!("native touch unavailable: {e}")).ok())
                .flatten(),
            touch_target: None,
        }
    }

    pub fn set_layout(&mut self, displays: &[DisplayInfo]) {
        self.outputs = displays
            .iter()
            .map(|d| (d.display_id.clone(), d.display_name.clone()))
            .collect();
        self.last_hover = None;
        self.last_hover_aimed = false;
        if super::niri::active() {
            let layout = super::niri::Layout::query().ok();
            self.rects = layout.as_ref().map(|l| l.rects()).unwrap_or_default();
            if let Some(touch) = &mut self.touch {
                touch.report(3, None);
                self.touch_target = (|| {
                    let output = std::env::var("PICO_TOUCH_OUTPUT").ok()?;
                    let transform = layout.as_ref()?.output_transform(&output)?;
                    panel_position(transform, 0., 0.)?;
                    Some((output, transform.into()))
                })();
            }
        } else {
            self.rects = super::display::detect_logical_rects();
            fill_missing_display_rects(&mut self.rects, displays);
        }
        self.bounds = LayoutBounds::from_rects(&self.rects);
    }

    fn native_touch(&mut self, id: &str, action: i32, x: f32, y: f32) -> bool {
        let Some((output, transform)) = &self.touch_target else { return false; };
        if self.outputs.get(id) != Some(output) { return false; }
        let Some(touch) = &mut self.touch else { return false; };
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

    fn emit(&mut self, type_: u16, code: u16, value: i32) {
        if let Some(p) = self.pointer.as_mut() {
            match (type_, code) {
                (EV_KEY, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE) => {
                    p.button(code, value != 0);
                    return;
                }
                (EV_REL, REL_HWHEEL | REL_WHEEL) => {
                    p.scroll_axis(code == REL_HWHEEL, value);
                    return;
                }
                (EV_REL, REL_X) => {
                    p.relative(value.into(), 0.);
                    return;
                }
                (EV_REL, REL_Y) => {
                    p.relative(0., value.into());
                    return;
                }
                _ => {}
            }
        }
        if self.file.is_some() {
            self.pending.push(InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_,
                code,
                value,
            });
        }
    }

    fn sync(&mut self) {
        if let Some(p) = self.pointer.as_mut() {
            p.frame();
        }
        if self.pending.is_empty() {
            return;
        }
        let Some(ref mut f) = self.file else {
            return;
        };
        self.pending.push(InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        });
        let report = encode_report(&self.pending);
        let _ = f.write_all(report);
        self.pending.clear();
    }

    fn move_abs_norm(&mut self, x_norm: f32, y_norm: f32) {
        if !x_norm.is_finite() || !y_norm.is_finite() {
            return;
        }
        if let Some(p) = self.pointer.as_mut() {
            p.absolute(
                (x_norm.clamp(0., 1.) * ABS_MAX as f32) as u32,
                (y_norm.clamp(0., 1.) * ABS_MAX as f32) as u32,
                ABS_MAX as u32 + 1,
                ABS_MAX as u32 + 1,
            );
            return;
        }
        let x = (x_norm.clamp(0.0, 1.0) * ABS_MAX as f32) as i32;
        let y = (y_norm.clamp(0.0, 1.0) * ABS_MAX as f32) as i32;
        self.emit(EV_ABS, ABS_X, x);
        self.emit(EV_ABS, ABS_Y, y);
    }

    fn aim(&mut self, id: &str, x: f32, y: f32) -> bool {
        let mapped = self
            .outputs
            .get(id)
            .and_then(|o| point_with_bounds(&self.rects, self.bounds, o, x, y));
        let Some((px, py, w, h)) = mapped else {
            // Preserve upstream KDE/X11 direct uinput positioning when display_id is
            // empty or the output rect wasn't mapped (e.g. X11 or early events).
            if self.pointer.is_none() && x.is_finite() && y.is_finite() {
                self.move_abs_norm(x, y);
                return true;
            }
            return false;
        };
        if let Some(p) = self.pointer.as_mut() {
            p.absolute(px, py, w, h);
        } else {
            self.move_abs_norm(px as f32 / w as f32, py as f32 / h as f32);
        }
        true
    }

    fn aim_last_hover_if_fresh(&mut self) {
        if self.last_hover_aimed {
            return;
        }
        let Some((id, x, y, ts)) = self.last_hover.as_ref() else {
            return;
        };
        if ts.elapsed() >= HOVER_AIM_MAX_AGE {
            self.last_hover = None;
            return;
        }
        let (id, x, y) = (id.clone(), *x, *y);
        if self.aim(&id, x, y) {
            self.last_hover_aimed = true;
        }
    }

    fn stop_smooth_scroll(&mut self) {
        if let Some(p) = self.pointer.as_mut() {
            p.stop_smooth_scroll();
        }
    }

    fn emit_scroll_ticks(&mut self, horizontal: bool, ticks: f64, continuous: bool) {
        if !ticks.is_finite() || ticks.abs() < 1e-4 {
            return;
        }
        if let Some(p) = self.pointer.as_mut() {
            if continuous || ticks.fract().abs() > 1e-3 {
                p.scroll_smooth(horizontal, ticks * 15.0);
            } else {
                p.stop_smooth_scroll();
                p.scroll_axis(horizontal, (ticks.round() as i32).clamp(-120, 120));
            }
            return;
        }
        let (hi_code, lo_code) = if horizontal {
            (REL_HWHEEL_HI_RES, REL_HWHEEL)
        } else {
            (REL_WHEEL_HI_RES, REL_WHEEL)
        };
        let hi_res = (ticks * 120.0).round().clamp(-14_400.0, 14_400.0) as i32;
        if hi_res != 0 {
            self.emit(EV_REL, hi_code, hi_res);
        }
        let whole = {
            let rem = if horizontal {
                &mut self.scroll_rem_x
            } else {
                &mut self.scroll_rem_y
            };
            *rem += ticks;
            let whole = rem.trunc();
            if whole.abs() >= 1.0 {
                *rem -= whole;
            }
            whole
        };
        if whole.abs() >= 1.0 {
            self.emit(EV_REL, lo_code, (whole as i32).clamp(-120, 120));
        }
    }

    pub fn release_buttons(&mut self) {
        self.last_hover = None;
        self.last_hover_aimed = false;
        self.reset_joystick_scroll();
        if let Some(touch) = &mut self.touch { touch.report(3, None); }
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
            self.emit(EV_KEY, code, 0);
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

    pub fn handle_controller_button(&mut self, ev: &ControllerButtonEvent, legacy_10_6_6: bool) {
        let Ok(hand) = SideType::try_from(ev.hand_side) else {
            return;
        };
        let swapped = self.joystick.swap_axes_override.unwrap_or(legacy_10_6_6);
        let (hx, vy) = map_joystick_axes(ev.joystick_x, ev.joystick_y, swapped);
        if ev.active && (ev.joystick_x.abs() > 0.2 || ev.joystick_y.abs() > 0.2)
            && self.should_log_scroll(3, ev.hand_side, 0)
        {
            debug!(
                hand = ev.hand_side,
                jx = ev.joystick_x,
                jy = ev.joystick_y,
                hx,
                vy,
                swapped,
                "desktop joystick ControllerButtonEvent"
            );
        }
        let now = Instant::now();
        self.joystick.update_hand(hand, ev.active, hx, vy, now);
        if self.joystick.scrolling {
            let (vx, vy) = self.joystick.pick_velocity(now);
            if vx == 0.0 && vy == 0.0 {
                self.stop_smooth_scroll();
                self.scroll_rem_x = 0.0;
                self.scroll_rem_y = 0.0;
                self.sync();
                self.joystick.scrolling = false;
                self.joystick.last_tick = None;
            }
        }
    }

    pub fn joystick_scroll_active(&self) -> bool {
        self.joystick.is_active_at(Instant::now())
    }

    pub fn tick_joystick_scroll(&mut self) {
        let now = Instant::now();
        let (vx, vy) = self.joystick.pick_velocity(now);
        if vx != 0.0 || vy != 0.0 {
            let dt = self
                .joystick
                .last_tick
                .map(|t| now.saturating_duration_since(t).as_secs_f64().clamp(0.001, 0.050))
                .unwrap_or(0.016);
            self.joystick.last_tick = Some(now);
            self.aim_last_hover_if_fresh();
            self.emit_scroll_ticks(false, vy * dt, true);
            self.emit_scroll_ticks(true, vx * dt, true);
            self.sync();
            self.joystick.scrolling = true;
        } else if self.joystick.scrolling {
            self.stop_smooth_scroll();
            self.scroll_rem_x = 0.0;
            self.scroll_rem_y = 0.0;
            self.sync();
            self.joystick.scrolling = false;
            self.joystick.last_tick = None;
        }
    }

    pub fn reset_joystick_scroll(&mut self) {
        self.joystick.clear_sticks();
        self.scroll_rem_x = 0.0;
        self.scroll_rem_y = 0.0;
        if self.joystick.scrolling {
            self.joystick.scrolling = false;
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
            "Desktop MotionEvent"
        );
        if ev.action_event == 8 || ev.axis_type != 0 || ev.axis_value != 0 {
            if self.should_log_scroll(1, ev.action_event, ev.axis_type) {
                debug!(
                    display = %ev.display_id,
                    action = ev.action_event,
                    axis_type = ev.axis_type,
                    axis_value = ev.axis_value,
                    x = ev.normalized_x,
                    y = ev.normalized_y,
                    mapped = ?scroll_motion(ev.action_event, ev.axis_type, ev.axis_value),
                    "desktop scroll MotionEvent"
                );
            }
        }
        if let Some((axis, steps)) = scroll_motion(ev.action_event, ev.axis_type, ev.axis_value) {
            // Scrolling is independent of hover/touch mode. Some packets carry only
            // the axis delta: do not require a usable absolute position in that case.
            if self.outputs.contains_key(&ev.display_id)
                || ev.display_id.is_empty()
                || self.pointer.is_none()
            {
                let has_pos = (0.0..=1.0).contains(&ev.normalized_x)
                    && (0.0..=1.0).contains(&ev.normalized_y)
                    && (ev.normalized_x != 0.0 || ev.normalized_y != 0.0);
                if has_pos {
                    self.aim(&ev.display_id, ev.normalized_x, ev.normalized_y);
                } else {
                    self.aim_last_hover_if_fresh();
                }
                self.joystick.note_native_scroll(Instant::now());
                self.emit_scroll_ticks(axis == REL_HWHEEL, motion_scroll_ticks(steps), false);
                self.sync();
            }
            return;
        }
        if matches!(ev.action_event, 0..=3)
            && self.native_touch(&ev.display_id, ev.action_event, ev.normalized_x, ev.normalized_y)
        {
            return;
        }
        match ev.action_event {
            3 => {
                self.release_buttons();
                return;
            }
            10 => {
                self.last_hover = None;
                self.last_hover_aimed = false;
                return;
            }
            0 | 1 | 2 => {}
            7 | 9 => {
                if self.outputs.contains_key(&ev.display_id) {
                    self.last_hover = Some((
                        ev.display_id.clone(),
                        ev.normalized_x,
                        ev.normalized_y,
                        Instant::now(),
                    ));
                    self.last_hover_aimed = self.passive_hover;
                }
                if !self.passive_hover {
                    return;
                }
            }
            _ => return, // outside carries no actionable position
        }
        if !self.aim(&ev.display_id, ev.normalized_x, ev.normalized_y) && ev.action_event != 1 {
            return;
        }

        // Android MotionEvent action mapping: 0=DOWN, 1=UP, 2=MOVE, 7=HOVER_MOVE, 8=SCROLL
        match ev.action_event {
            0 => self.emit(EV_KEY, BTN_LEFT, 1),
            1 => self.emit(EV_KEY, BTN_LEFT, 0),
            _ => {}
        }
        self.sync();
    }

    pub fn handle_multi_motion(&mut self, ev: &MultiMotionEvent) {
        if ev.action_masked == 3 {
            self.release_buttons();
            return;
        }
        if !matches!(ev.action_masked, 0 | 1 | 2 | 5 | 6 | 11 | 12)
            && !(self.passive_hover && matches!(ev.action_masked, 7 | 9))
        {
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
            if !self.aim(&ev.display_id, p.x_norm, p.y_norm) && !matches!(ev.action_masked, 1 | 12)
            {
                return;
            }

            match MultiMotionActionMasked::try_from(ev.action_masked).ok() {
                Some(MultiMotionActionMasked::KMultiMotionActionDown)
                | Some(MultiMotionActionMasked::KMultiMotionActionButtonPress) => {
                    let btn = match ev.buttons.unwrap_or(1) {
                        2 => BTN_RIGHT,
                        4 => BTN_MIDDLE,
                        _ => BTN_LEFT,
                    };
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
            if self.native_touch(&ev.display_id, t.event_type, t.pos_x, t.pos_y) { continue; }
            match TouchEventType::try_from(t.event_type) {
                Ok(
                    TouchEventType::KTouchEventTypeDown
                    | TouchEventType::KTouchEventTypeUp
                    | TouchEventType::KTouchEventTypeMove,
                ) => {}
                Ok(TouchEventType::KTouchEventTypeHover) if self.passive_hover => {}
                _ => continue,
            }
            if !self.aim(&ev.display_id, t.pos_x, t.pos_y)
                && t.event_type != TouchEventType::KTouchEventTypeUp as i32
            {
                continue;
            }

            match TouchEventType::try_from(t.event_type).ok() {
                Some(TouchEventType::KTouchEventTypeDown) => self.emit(EV_KEY, BTN_LEFT, 1),
                Some(TouchEventType::KTouchEventTypeUp) => self.emit(EV_KEY, BTN_LEFT, 0),
                _ => {}
            }
            self.sync();
        }
    }

    pub fn handle_input_device(&mut self, ev: &InputDeviceEvent) {
        let dev_type =
            InputDeviceType::try_from(ev.r#type).unwrap_or(InputDeviceType::KInputDeviceNone);
        debug!(
            ?dev_type,
            keycode = ev.keycode,
            down = ev.down,
            "Desktop InputDeviceEvent"
        );
        match dev_type {
            InputDeviceType::KInputDeviceMouse => {
                if ev.keycode == 101 || ev.relative.as_ref().is_some_and(|r| r.z != 0.0) {
                    if self.should_log_scroll(2, ev.keycode, 0) {
                        debug!(
                            keycode = ev.keycode,
                            down = ev.down,
                            rel = ?ev.relative,
                            "desktop scroll InputDeviceEvent"
                        );
                    }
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
                if let Some(rel) = ev
                    .relative
                    .as_ref()
                    .filter(|r| r.x != 0. || r.y != 0. || r.z != 0.)
                {
                    if let Some(p) = self.pointer.as_mut() {
                        if rel.x.is_finite() && rel.y.is_finite() && (rel.x != 0. || rel.y != 0.) {
                            p.relative(rel.x.into(), rel.y.into());
                        }
                    } else {
                        if rel.x != 0.0 {
                            self.emit(EV_REL, REL_X, rel.x as i32);
                        }
                        if rel.y != 0.0 {
                            self.emit(EV_REL, REL_Y, rel.y as i32);
                        }
                    }
                    if rel.z.is_finite() && rel.z != 0.0 {
                        self.joystick.note_native_scroll(Instant::now());
                        self.emit_scroll_ticks(false, f64::from(rel.z), false);
                    }
                } else if let Some(abs) = &ev.absolute {
                    self.move_abs_norm(abs.x, abs.y);
                }
                if ev.keycode > 0 {
                    let btn = match ev.keycode {
                        1 | 272 => Some(BTN_LEFT),
                        2 | 273 => Some(BTN_RIGHT),
                        3 | 274 => Some(BTN_MIDDLE),
                        _ => None,
                    };
                    if let Some(btn) = btn {
                        self.emit(EV_KEY, btn, if ev.down { 1 } else { 0 });
                    }
                }
                self.sync();
            }
            InputDeviceType::KInputDeviceKeyboardUInput => {
                // Direct Linux evdev keycode!
                if ev.keycode > 0 && ev.keycode < 256 {
                    self.emit(EV_KEY, ev.keycode as u16, if ev.down { 1 } else { 0 });
                    self.sync();
                }
            }
            InputDeviceType::KInputDeviceKeyboardAndroid
            | InputDeviceType::KInputDeviceKeyboardWindows
            | InputDeviceType::KInputDeviceKeyboardApple => {
                if let Some(code) = map_basic_keycode(dev_type, ev.keycode) {
                    self.emit(EV_KEY, code, if ev.down { 1 } else { 0 });
                    self.sync();
                }
            }
            _ => {}
        }
    }
}

impl Drop for VirtualInputDevice {
    fn drop(&mut self) {
        if let Some(ref f) = self.file {
            unsafe {
                let _ = libc::ioctl(f.as_raw_fd(), UI_DEV_DESTROY);
            }
        }
    }
}

/// Basic mapping for Android/Windows virtual keycodes to Linux evdev keycodes.
fn map_basic_keycode(dev_type: InputDeviceType, kc: i32) -> Option<u16> {
    match dev_type {
        InputDeviceType::KInputDeviceKeyboardAndroid => match kc {
            // AKEYCODE_0..9 (7..16) -> KEY_0..9
            7 => Some(11),
            8..=16 => Some((kc - 6) as u16),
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
            0x08 => Some(14), // VK_BACK
            0x09 => Some(15), // VK_TAB
            0x0D => Some(28), // VK_RETURN
            0x1B => Some(1),  // VK_ESCAPE
            0x20 => Some(57), // VK_SPACE
            _ => None,
        },
        _ => None,
    }
}

fn fill_missing_display_rects(
    rects: &mut HashMap<String, LogicalMonitorRect>,
    displays: &[DisplayInfo],
) {
    for d in displays {
        let Some(r) = d
            .current_resolution
            .as_ref()
            .filter(|r| r.width.is_finite() && r.height.is_finite())
        else {
            continue;
        };
        rects
            .entry(d.display_name.clone())
            .or_insert(LogicalMonitorRect {
                x: d.origin_x.round() as i32,
                y: d.origin_y.round() as i32,
                width: (r.width.round() as i32).max(1),
                height: (r.height.round() as i32).max(1),
            });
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
        let events = [
            event(EV_KEY, BTN_LEFT, 1),
            event(EV_SYN, SYN_REPORT, 0),
        ];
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
    assert!(std::fs::read_to_string("/proc/bus/input/devices").unwrap()
        .contains("PICO Connect Touchscreen"));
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
    assert_eq!(joystick_scroll_velocity(0.15, -0.19, 1.0, false), (0.0, 0.0));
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
        speed: 1.0,
        invert_y: false,
        swap_axes_override: None,
        left: None,
        right: None,
        last_tick: None,
        last_native_scroll: None,
        scrolling: false,
    };
    let t0 = Instant::now();
    scroller.update_hand(SideType::KSideRight, true, 0.0, -0.8, t0);
    assert!(scroller.is_active_at(t0));
    let (_, vy) = scroller.pick_velocity(t0);
    assert!(vy < 0.0);

    // Native scroll suppresses joystick scrolling for 500ms
    scroller.note_native_scroll(t0);
    assert_eq!(scroller.pick_velocity(t0 + Duration::from_millis(100)), (0.0, 0.0));
    assert!((scroller.pick_velocity(t0 + Duration::from_millis(600))).1 == 0.0); // > 300ms stale too!

    // Fresh update after native suppression expires resumes
    let t1 = t0 + Duration::from_millis(600);
    scroller.update_hand(SideType::KSideRight, true, 0.0, 1.0, t1);
    assert!(scroller.pick_velocity(t1).1 > 0.0);
    assert_eq!(scroller.pick_velocity(t1 + Duration::from_millis(350)), (0.0, 0.0));
}

#[cfg(test)]
#[test]
fn input_device_wheel_keycode_101_does_not_click_left_button() {
    use crate::proto::ps_rpc::Vector;
    let mut dev = VirtualInputDevice {
        file: None,
        pointer: None,
        outputs: HashMap::new(),
        rects: HashMap::new(),
        bounds: None,
        passive_hover: false,
        last_hover: None,
        last_hover_aimed: false,
        scroll_rem_x: 0.0,
        scroll_rem_y: 0.0,
        joystick: JoystickScroller::from_env(),
        last_scroll_log: None,
        touch: None,
        touch_target: None,
        pending: Vec::new(),
    };
    let ev = InputDeviceEvent {
        r#type: InputDeviceType::KInputDeviceMouse as i32,
        keycode: 101,
        down: true,
        relative: Some(Vector { x: 0.0, y: -2.0, z: 0.0 }),
        absolute: None,
    };
    dev.handle_input_device(&ev);
    assert!(dev.joystick.last_native_scroll.is_some());
    assert!(!dev.pending.iter().any(|e| e.type_ == EV_KEY && e.code == BTN_LEFT));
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
        pointer: None,
        outputs: HashMap::new(),
        rects,
        bounds,
        passive_hover: true,
        last_hover: None,
        last_hover_aimed: false,
        scroll_rem_x: 0.0,
        scroll_rem_y: 0.0,
        joystick: JoystickScroller::from_env(),
        last_scroll_log: None,
        touch: None,
        touch_target: None,
        pending: Vec::new(),
    };
    assert!(uinput_dev.aim("", 0.5, 0.5));
    assert!(uinput_dev.aim("unknown", 0.25, 0.75));
}
