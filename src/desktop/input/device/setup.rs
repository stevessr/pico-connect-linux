use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::time::Duration;

use tracing::{info, warn};

use super::super::joystick::{
    BINDING_COUNT, BUTTON_NATIVE, CONTROLLER_BUTTON_MASKS, DesktopInputTuning,
    EXTRA_CONTROLLER_KEYS, FlickCalibration, FlickPhase, JoystickScroller, STICK_FIRST,
};
use super::super::keymap::DEFAULT_BACK_BUTTON_KEYCODE;
use super::super::seam::NativeControllerSeam;
use super::super::uinput::{
    ABS_MAX, ABS_X, ABS_Y, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, EV_ABS, EV_KEY, EV_REL, EV_SYN,
    InputAbsinfo, InputId, REL_HWHEEL, REL_HWHEEL_HI_RES, REL_WHEEL, REL_WHEEL_HI_RES, REL_X,
    REL_Y, Touchscreen, UI_ABS_SETUP, UI_DEV_CREATE, UI_DEV_SETUP, UI_SET_ABSBIT, UI_SET_EVBIT,
    UI_SET_KEYBIT, UI_SET_RELBIT, UinputAbsSetup, UinputPointer, UinputSetup,
};
use super::{CursorPolicy, LONG_PRESS_MIN, TouchConfig, VirtualInputDevice, parse_long_press_ms};
use crate::desktop::pointer::{Pointer, PointerBackend};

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
        let keyboard = if crate::desktop::niri::active()
            && std::env::var_os("PICO_WAYLAND_KEYBOARD").is_none_or(|v| v != "0")
        {
            super::wayland_keyboard::NativeKeyboard::open()
                .inspect(|_| info!("desktop keyboard uses Wayland virtual keyboard"))
                .map_err(|err| warn!(%err, "Wayland keyboard unavailable; using uinput"))
                .ok()
        } else {
            None
        };
        let mouse = native.is_none() && x11.is_none();
        let file = if mouse || keyboard.is_none() {
            Self::create_uinput(mouse)
                .map_err(|e| warn!(err = %e, "{}", crate::i18n::tr("uinput unavailable", "uinput 不可用")))
                .ok()
        } else {
            None
        };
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
        let mut device = Self::with_backend(file, pointer, touch_config, native_pointer && want_touch);
        device.keyboard = keyboard;
        device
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

    pub(in crate::desktop::input) fn with_backend(
        file: Option<File>,
        pointer: Box<dyn PointerBackend>,
        touch_config: TouchConfig,
        want_touch: bool,
    ) -> Self {
        let seam_enabled = pointer.native()
            && std::env::var("PICO_NIRI_CONTROLLER_SEAM_HOLD").as_deref() != Ok("0");
        Self {
            file,
            keyboard: None,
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

    pub(in crate::desktop::input) fn apply_input_config(&mut self, tuning: &DesktopInputTuning, calibration: Option<FlickCalibration>) {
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
    pub(in crate::desktop::input) fn keyboard_owned(&self, code:u16)->bool {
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

    pub(in crate::desktop::input) fn create_uinput(mouse: bool) -> anyhow::Result<File> {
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
}
