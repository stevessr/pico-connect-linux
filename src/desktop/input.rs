//! Linux `/dev/uinput` virtual mouse & keyboard input injector.
//!
//! Translates PICO Connect desktop input events (`MotionEvent`, `MultiMotionEvent`,
//! `MultipleTouchEvent`, `InputDeviceEvent`) into Linux kernel evdev events so pointer
//! clicks, scrolling, and keyboard typing work on both Wayland (KDE Plasma) and X11!

use super::{
    display::LogicalMonitorRect,
    pointer::{Pointer, point},
};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;

use tracing::{debug, info, warn};

use crate::proto::ps_rpc::pico_connect::{
    DisplayInfo, InputDeviceEvent, InputDeviceType, MotionEvent, MultiMotionActionMasked,
    MultiMotionEvent, MultipleTouchEvent, TouchEventType,
};

// Linux evdev constants
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const SYN_REPORT: u16 = 0x00;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_WHEEL: u16 = 0x08;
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

pub struct VirtualInputDevice {
    file: Option<File>,
    pointer: Option<Pointer>,
    outputs: HashMap<String, String>,
    rects: HashMap<String, LogicalMonitorRect>,
    passive_hover: bool,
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
            passive_hover: !super::niri::active()
                || std::env::var("PICO_POINTER_HOVER").as_deref() == Ok("1"),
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
        }
        if self.rects.is_empty() && !super::niri::active() {
            self.rects = displays
                .iter()
                .filter_map(|d| {
                    let r = d.current_resolution.as_ref()?;
                    Some((
                        d.display_name.clone(),
                        LogicalMonitorRect {
                            x: d.origin_x.round() as i32,
                            y: d.origin_y.round() as i32,
                            width: r.width.round() as i32,
                            height: r.height.round() as i32,
                        },
                    ))
                })
                .collect();
        }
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
                (EV_REL, REL_WHEEL) => {
                    p.scroll(value);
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
        if let Some(p) = &self.pointer {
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
        if let Some(p) = &self.pointer {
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
        let Some((px, py, w, h)) = self
            .outputs
            .get(id)
            .and_then(|o| point(&self.rects, o, x, y))
        else {
            return false;
        };
        if let Some(p) = &self.pointer {
            p.absolute(px, py, w, h);
        } else {
            self.move_abs_norm(px as f32 / w as f32, py as f32 / h as f32);
        }
        true
    }

    pub fn release_buttons(&mut self) {
        if let Some(touch) = &mut self.touch { touch.report(3, None); }
        for code in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
            self.emit(EV_KEY, code, 0);
        }
        self.sync();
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
            0 | 1 | 2 | 8 => {}
            7 | 9 if self.passive_hover => {}
            _ => return, // hover-exit/outside carries no actionable position
        }
        if !self.aim(&ev.display_id, ev.normalized_x, ev.normalized_y) && ev.action_event != 1 {
            return;
        }

        // Android MotionEvent action mapping: 0=DOWN, 1=UP, 2=MOVE, 7=HOVER_MOVE, 8=SCROLL
        match ev.action_event {
            0 => self.emit(EV_KEY, BTN_LEFT, 1),
            1 => self.emit(EV_KEY, BTN_LEFT, 0),
            8 => {
                if ev.axis_value != 0 {
                    self.emit(EV_REL, REL_WHEEL, ev.axis_value);
                }
            }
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
                if let Some(rel) = ev
                    .relative
                    .as_ref()
                    .filter(|r| r.x != 0. || r.y != 0. || r.z != 0.)
                {
                    if let Some(p) = &self.pointer {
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
                    if rel.z != 0.0 {
                        self.emit(EV_REL, REL_WHEEL, rel.z as i32);
                    }
                } else if let Some(abs) = &ev.absolute {
                    self.move_abs_norm(abs.x, abs.y);
                }
                if ev.keycode > 0 {
                    let btn = match ev.keycode {
                        1 | 272 => BTN_LEFT,
                        2 | 273 => BTN_RIGHT,
                        3 | 274 => BTN_MIDDLE,
                        _ => BTN_LEFT,
                    };
                    self.emit(EV_KEY, btn, if ev.down { 1 } else { 0 });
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
