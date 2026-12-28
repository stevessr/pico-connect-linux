use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::Duration;

use tracing::{debug, warn};

use crate::desktop::pointer::PointerBackend;

// Linux evdev constants
pub(super) const EV_SYN: u16 = 0x00;
pub(super) const EV_KEY: u16 = 0x01;
pub(super) const EV_REL: u16 = 0x02;
pub(super) const EV_ABS: u16 = 0x03;

pub(super) const SYN_REPORT: u16 = 0x00;
pub(super) const REL_X: u16 = 0x00;
pub(super) const REL_Y: u16 = 0x01;
pub(super) const REL_HWHEEL: u16 = 0x06;
pub(super) const REL_WHEEL: u16 = 0x08;
pub(super) const REL_WHEEL_HI_RES: u16 = 0x0b;
pub(super) const REL_HWHEEL_HI_RES: u16 = 0x0c;
pub(super) const ABS_X: u16 = 0x00;
pub(super) const ABS_Y: u16 = 0x01;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

// uinput ioctl numbers (x86_64 Linux)
pub(super) const UI_DEV_CREATE: libc::c_ulong = 0x5501;
pub(super) const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
pub(super) const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
pub(super) const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
pub(super) const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
pub(super) const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
pub(super) const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
pub(super) const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;

pub const ABS_MAX: i32 = 32767;

#[repr(C)]
pub(super) struct InputId {
    pub(super) bustype: u16,
    pub(super) vendor: u16,
    pub(super) product: u16,
    pub(super) version: u16,
}

#[repr(C)]
pub(super) struct UinputSetup {
    pub(super) id: InputId,
    pub(super) name: [u8; 80],
    pub(super) ff_effects_max: u32,
}

#[repr(C)]
pub(super) struct InputAbsinfo {
    pub(super) value: i32,
    pub(super) minimum: i32,
    pub(super) maximum: i32,
    pub(super) fuzz: i32,
    pub(super) flat: i32,
    pub(super) resolution: i32,
}

#[repr(C)]
pub(super) struct UinputAbsSetup {
    pub(super) code: u16,
    pub(super) absinfo: InputAbsinfo,
}

#[repr(C)]
pub struct InputEvent {
    pub(super) tv_sec: libc::time_t,
    pub(super) tv_usec: libc::suseconds_t,
    pub(super) type_: u16,
    pub(super) code: u16,
    pub(super) value: i32,
}

impl InputEvent {
    pub(super) fn new(type_: u16, code: u16, value: i32) -> Self {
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
pub(super) struct UinputPointer {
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
pub(super) fn encode_report(events: &[InputEvent]) -> &[u8] {
    const _: () = assert!(
        std::mem::size_of::<InputEvent>()
            == std::mem::size_of::<libc::time_t>() + std::mem::size_of::<libc::suseconds_t>() + 8
    );
    // SAFETY: repr(C), initialized integer fields and no padding (asserted above).
    unsafe { std::slice::from_raw_parts(events.as_ptr().cast(), std::mem::size_of_val(events)) }
}

// PICO's MultipleTouchEvent has no contact ID. Use a single native contact
// rather than guessing identities from positions or event order.
pub(super) struct Touchscreen {
    pub(super) file: File,
    pub(super) down: bool,
    pub(super) id: i32,
    pub(super) events: Vec<InputEvent>,
}

impl Touchscreen {
    /// The kernel's name for the device (`inputNN`), from `UI_GET_SYSNAME`.
    pub(super) fn sysname(&self) -> Option<String> {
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

    pub(super) fn open() -> std::io::Result<Self> {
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

    pub(super) fn report(&mut self, action: i32, xy: Option<(f32, f32)>) {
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
pub(super) fn bind_touchscreen_to_output(sysname: &str, output: &str) {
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

pub(super) fn panel_position(transform: &str, x: f32, y: f32) -> Option<(f32, f32)> {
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
