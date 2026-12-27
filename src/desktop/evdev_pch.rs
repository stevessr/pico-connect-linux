//! Fallback PC-to-HMD mouse & keyboard capture using Linux `evdev` (`EVIOCGRAB`).
//!
//! Used as Plan B when Wayland native capture (Plan A: `zwlr_layer_shell_v1` +
//! `zwp_pointer_constraints_v1` + `zwp_relative_pointer_manager_v1`) is unavailable
//! or rejected by the compositor.
//!
//! - Monitors physical `/dev/input/event*` keyboards & mice passively while idle.
//! - Pressing `Ctrl+Alt+P` (after releasing the hotkey) grabs all physical keyboards & mice
//!   exclusively via `EVIOCGRAB` and forwards all events as `InputDeviceEvent` to the HMD.
//! - Pressing `Ctrl+Alt+Esc` or `Ctrl+Alt+P` (or receiving `ReleasePchCapture` from the HMD/GUI)
//!   releases `EVIOCGRAB` and returns input to the Linux desktop.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, bail};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

use crate::desktop::pch_portal::set_portal_status;
use crate::proto::ps_rpc::Vector;
use crate::proto::ps_rpc::pico_connect::{InputDeviceEvent, InputDeviceType};
use crate::runtime::{RuntimeState, TrackingControlCmd, push_runtime_log};

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

const KEY_ESC: u16 = 1;
const KEY_P: u16 = 25;
const KEY_LEFTCTRL: u16 = 29;
const KEY_A: u16 = 30;
const KEY_Z: u16 = 44;
const KEY_LEFTALT: u16 = 56;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_RIGHTALT: u16 = 100;

const EVIOCGRAB: libc::c_ulong = 0x4004_4590;

const fn eviocgname(len: u32) -> libc::c_ulong {
    ((2u32 << 30) | (len << 16) | ((b'E' as u32) << 8) | 0x06) as libc::c_ulong
}

const fn eviocgbit(ev: u32, len: u32) -> libc::c_ulong {
    ((2u32 << 30) | (len << 16) | ((b'E' as u32) << 8) | (0x20 + ev)) as libc::c_ulong
}

fn test_bit(bits: &[u8], bit: usize) -> bool {
    let byte = bit / 8;
    let offset = bit % 8;
    byte < bits.len() && (bits[byte] & (1 << offset)) != 0
}

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceKind {
    Keyboard,
    Mouse,
    Both,
}

struct EvdevDevice {
    file: File,
    name: String,
    #[allow(dead_code)]
    kind: DeviceKind,
    grabbed: bool,
}

impl EvdevDevice {
    fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    fn set_grab(&mut self, grab: bool) -> bool {
        if self.grabbed == grab {
            return true;
        }
        let arg: libc::c_int = if grab { 1 } else { 0 };
        let rc = unsafe { libc::ioctl(self.fd(), EVIOCGRAB, arg) };
        if rc == 0 {
            self.grabbed = grab;
            true
        } else {
            debug!(
                dev = %self.name,
                grab,
                err = %std::io::Error::last_os_error(),
                "{}", crate::i18n::tr("evdev EVIOCGRAB failed", "evdev EVIOCGRAB 失败")
            );
            false
        }
    }
}

impl Drop for EvdevDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = unsafe { libc::ioctl(self.fd(), EVIOCGRAB, 0 as libc::c_int) };
            self.grabbed = false;
        }
    }
}

fn probe_evdev_devices() -> Result<Vec<EvdevDevice>> {
    let mut devices = Vec::new();
    let mut entries: Vec<PathBuf> = std::fs::read_dir("/dev/input")
        .context("reading /dev/input")?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("event"))
        })
        .collect();
    entries.sort();

    let mut permission_denied = 0usize;
    for path in entries {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                permission_denied += 1;
                continue;
            }
            Err(_) => continue,
        };
        let fd = file.as_raw_fd();

        let mut name_buf = [0u8; 256];
        let name_len = unsafe {
            libc::ioctl(
                fd,
                eviocgname(name_buf.len() as u32),
                name_buf.as_mut_ptr(),
            )
        };
        let name = if name_len > 0 {
            let nul = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
            String::from_utf8_lossy(&name_buf[..nul]).into_owned()
        } else {
            path.display().to_string()
        };

        // Never grab our own virtual uinput devices!
        if name.starts_with("PICO Connect") {
            continue;
        }

        let mut ev_bits = [0u8; 8];
        if unsafe { libc::ioctl(fd, eviocgbit(0, ev_bits.len() as u32), ev_bits.as_mut_ptr()) } < 0
        {
            continue;
        }

        let mut is_kb = false;
        let mut is_mouse = false;

        if test_bit(&ev_bits, EV_KEY as usize) {
            let mut key_bits = [0u8; 96];
            if unsafe {
                libc::ioctl(
                    fd,
                    eviocgbit(EV_KEY as u32, key_bits.len() as u32),
                    key_bits.as_mut_ptr(),
                )
            } >= 0
            {
                let has_alpha = (KEY_A..=KEY_Z).any(|k| test_bit(&key_bits, k as usize));
                let has_esc = test_bit(&key_bits, KEY_ESC as usize);
                if has_alpha && has_esc {
                    is_kb = true;
                }
                if test_bit(&key_bits, BTN_LEFT as usize) && test_bit(&ev_bits, EV_REL as usize) {
                    let mut rel_bits = [0u8; 4];
                    if unsafe {
                        libc::ioctl(
                            fd,
                            eviocgbit(EV_REL as u32, rel_bits.len() as u32),
                            rel_bits.as_mut_ptr(),
                        )
                    } >= 0
                        && test_bit(&rel_bits, REL_X as usize)
                        && test_bit(&rel_bits, REL_Y as usize)
                    {
                        is_mouse = true;
                    }
                }
            }
        }

        let kind = match (is_kb, is_mouse) {
            (true, true) => DeviceKind::Both,
            (true, false) => DeviceKind::Keyboard,
            (false, true) => DeviceKind::Mouse,
            (false, false) => continue,
        };

        debug!(path = %path.display(), name = %name, "{}", crate::i18n::tr("opened evdev device for PCH fallback", "已打开 evdev 设备作为 PCH 后备输入"));
        devices.push(EvdevDevice {
            file,
            name,
            kind,
            grabbed: false,
        });
    }

    if devices.is_empty() {
        if permission_denied > 0 {
            bail!(
                "permission denied opening /dev/input/event* ({permission_denied} devices; ensure user is in the `input` group)"
            );
        }
        bail!("no usable evdev keyboard/mouse devices found in /dev/input");
    }

    Ok(devices)
}

fn read_input_events_into(file: &File, out: &mut Vec<libc::input_event>) -> std::io::Result<usize> {
    let mut buf = [0u8; std::mem::size_of::<libc::input_event>() * 64];
    let fd = file.as_raw_fd();
    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let sz = std::mem::size_of::<libc::input_event>();
    let count = (n as usize) / sz;
    for i in 0..count {
        let mut ev = std::mem::MaybeUninit::<libc::input_event>::uninit();
        unsafe {
            std::ptr::copy_nonoverlapping(
                buf.as_ptr().add(i * sz),
                ev.as_mut_ptr() as *mut u8,
                sz,
            );
            out.push(ev.assume_init());
        }
    }
    Ok(count)
}

fn create_evdev_epoll(devices: &[EvdevDevice]) -> Result<AsyncFd<OwnedFd>> {
    let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd < 0 {
        return Err(std::io::Error::last_os_error()).context("epoll_create1 for evdev PCH failed");
    }
    let epfd = unsafe { OwnedFd::from_raw_fd(epfd) };
    for (idx, dev) in devices.iter().enumerate() {
        let mut ev = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: idx as u64,
        };
        let rc = unsafe {
            libc::epoll_ctl(epfd.as_raw_fd(), libc::EPOLL_CTL_ADD, dev.file.as_raw_fd(), &mut ev)
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("epoll_ctl ADD failed for {}", dev.name));
        }
    }
    // SAFETY: `epfd` is an exclusively owned `OwnedFd` created for this `AsyncFd`
    // and will not be closed independently while registered with tokio.
    unsafe { AsyncFd::register(epfd) }.context("registering evdev epoll fd with tokio failed")
}

pub async fn run_evdev_pch_loop(
    cmd_tx: broadcast::Sender<TrackingControlCmd>,
    pch_input_tx: broadcast::Sender<InputDeviceEvent>,
    status: Arc<RwLock<RuntimeState>>,
    mut stop_rx: watch::Receiver<bool>,
    mut release_rx: tokio::sync::mpsc::Receiver<()>,
) -> Result<()> {
    let mut devices = probe_evdev_devices()?;
    let mut cmd_rx = cmd_tx.subscribe();

    let armed_msg = "Evdev PCH fallback armed (press Ctrl+Alt+P to toggle capture, Ctrl+Alt+Esc to release)";
    set_portal_status(&status, armed_msg);
    info!(
        devices = devices.len(),
        "{}",
        crate::i18n::tr(
            "Evdev PCH fallback armed (Ctrl+Alt+P to toggle, Ctrl+Alt+Esc to release)",
            "Evdev PCH 退化方案已就绪（按 Ctrl+Alt+P 切换捕获，按 Ctrl+Alt+Esc 释放）"
        )
    );
    push_runtime_log(
        &Some(Arc::clone(&status)),
        crate::i18n::tr(
            "PCH fallback active: evdev EVIOCGRAB (Ctrl+Alt+P to toggle)",
            "PCH 已退化为 evdev EVIOCGRAB 方案（按 Ctrl+Alt+P 切换进入/退出头显）",
        ),
    );

    let mut captured = false;
    let mut pending_grab = false;
    let mut left_ctrl_down = false;
    let mut right_ctrl_down = false;
    let mut left_alt_down = false;
    let mut right_alt_down = false;
    let mut p_down = false;
    let mut pressed_keys: HashSet<u16> = HashSet::new();
    let mut pressed_buttons: HashSet<i32> = HashSet::new();
    let mut rel_dx: i32 = 0;
    let mut rel_dy: i32 = 0;
    let mut rel_wheel: i32 = 0;
    let mut rel_hwheel: i32 = 0;

    let release_held_inputs = |pch_tx: &broadcast::Sender<InputDeviceEvent>,
                               keys: &mut HashSet<u16>,
                               buttons: &mut HashSet<i32>| {
        for btn in buttons.drain() {
            let _ = pch_tx.send(InputDeviceEvent {
                r#type: InputDeviceType::KInputDeviceMouse as i32,
                keycode: btn,
                down: false,
                relative: None,
                absolute: None,
            });
        }
        for key in keys.drain() {
            let _ = pch_tx.send(InputDeviceEvent {
                r#type: InputDeviceType::KInputDeviceKeyboardUInput as i32,
                keycode: i32::from(key),
                down: false,
                relative: None,
                absolute: None,
            });
        }
    };

    let ungrab_all = |devs: &mut [EvdevDevice],
                      captured: &mut bool,
                      pending_grab: &mut bool,
                      pressed_keys: &mut HashSet<u16>,
                      pressed_buttons: &mut HashSet<i32>| {
        *pending_grab = false;
        if *captured {
            release_held_inputs(&pch_input_tx, pressed_keys, pressed_buttons);
            for d in devs.iter_mut() {
                d.set_grab(false);
            }
            *captured = false;
            set_portal_status(&status, armed_msg);
        }
    };

    let epoll = create_evdev_epoll(&devices)?;
    let mut ready_events = [libc::epoll_event { events: 0, u64: 0 }; 32];
    let mut events_buf: Vec<libc::input_event> = Vec::with_capacity(64);

    loop {
        tokio::select! {
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            Ok(TrackingControlCmd::ReleasePchCapture { .. }) = cmd_rx.recv() => {
                if captured {
                    ungrab_all(&mut devices, &mut captured, &mut pending_grab, &mut pressed_keys, &mut pressed_buttons);
                    info!("{}", crate::i18n::tr("HMD returned cursor focus -> released evdev PCH grab", "头显交还光标焦点 -> 已释放 evdev PCH 捕获"));
                    // Acknowledge the completed release before replaying headset IME input.
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
            }
            Some(()) = release_rx.recv() => {
                if captured {
                    ungrab_all(&mut devices, &mut captured, &mut pending_grab, &mut pressed_keys, &mut pressed_buttons);
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive { active: false, show_cursor: false });
                }
            }
            ready = epoll.readable() => {
                let mut guard = ready?;
                let n_ready = unsafe {
                    libc::epoll_wait(
                        guard.get_inner().as_raw_fd(),
                        ready_events.as_mut_ptr(),
                        ready_events.len() as libc::c_int,
                        0,
                    )
                };
                if n_ready <= 0 {
                    guard.clear_ready();
                    continue;
                }
                guard.clear_ready();
                let mut release_now = false;
                for re in &ready_events[..n_ready as usize] {
                    let Some(dev) = devices.get_mut(re.u64 as usize) else {
                        continue;
                    };
                    if (re.events & (libc::EPOLLERR as u32 | libc::EPOLLHUP as u32)) != 0 {
                        // Detach hung/disconnected device fd so epoll never busy-spins.
                        let _ = unsafe {
                            libc::epoll_ctl(
                                guard.get_inner().as_raw_fd(),
                                libc::EPOLL_CTL_DEL,
                                dev.file.as_raw_fd(),
                                std::ptr::null_mut(),
                            )
                        };
                        continue;
                    }
                    events_buf.clear();
                    loop {
                        match read_input_events_into(&dev.file, &mut events_buf) {
                            Ok(n) if n > 0 => continue,
                            _ => break,
                        }
                    }
                    if events_buf.is_empty() {
                        continue;
                    }
                    for ev in events_buf.iter().copied() {
                        match ev.type_ {
                            EV_KEY => {
                                let down = ev.value != 0;
                                let is_repeat = ev.value == 2;
                                match ev.code {
                                    KEY_LEFTCTRL => left_ctrl_down = down,
                                    KEY_RIGHTCTRL => right_ctrl_down = down,
                                    KEY_LEFTALT => left_alt_down = down,
                                    KEY_RIGHTALT => right_alt_down = down,
                                    KEY_P => p_down = down,
                                    _ => {}
                                }
                                let ctrl = left_ctrl_down || right_ctrl_down;
                                let alt = left_alt_down || right_alt_down;

                                if !captured {
                                    if !is_repeat && down && ev.code == KEY_P && ctrl && alt {
                                        let (hmd_connected, portal_dialog_active) = status
                                            .read()
                                            .map(|s| (s.desktop_peer().is_some_and(|p| p.supports_pch()), s.portal_dialog_active()))
                                            .unwrap_or((false, false));
                                        if hmd_connected && !portal_dialog_active {
                                            pending_grab = true;
                                        }
                                    }
                                    continue;
                                }

                                // While captured: check Ctrl+Alt+Esc or Ctrl+Alt+P to release
                                if !is_repeat && down && ctrl && alt && (ev.code == KEY_ESC || ev.code == KEY_P) {
                                    release_now = true;
                                    break;
                                }

                                if is_repeat {
                                    continue;
                                }

                                let pico_btn = match ev.code {
                                    BTN_LEFT => Some(0),
                                    BTN_RIGHT => Some(1),
                                    BTN_MIDDLE => Some(2),
                                    BTN_SIDE => Some(3),
                                    BTN_EXTRA => Some(4),
                                    _ => None,
                                };
                                if let Some(btn) = pico_btn {
                                    if down {
                                        pressed_buttons.insert(btn);
                                    } else {
                                        pressed_buttons.remove(&btn);
                                    }
                                    let _ = pch_input_tx.send(InputDeviceEvent {
                                        r#type: InputDeviceType::KInputDeviceMouse as i32,
                                        keycode: btn,
                                        down,
                                        relative: None,
                                        absolute: None,
                                    });
                                } else if ev.code < BTN_LEFT {
                                    if down {
                                        pressed_keys.insert(ev.code);
                                    } else {
                                        pressed_keys.remove(&ev.code);
                                    }
                                    let _ = pch_input_tx.send(InputDeviceEvent {
                                        r#type: InputDeviceType::KInputDeviceKeyboardUInput as i32,
                                        keycode: i32::from(ev.code),
                                        down,
                                        relative: None,
                                        absolute: None,
                                    });
                                }
                            }
                            EV_REL if captured => {
                                match ev.code {
                                    REL_X => rel_dx += ev.value,
                                    REL_Y => rel_dy += ev.value,
                                    REL_WHEEL => rel_wheel += ev.value,
                                    REL_HWHEEL => rel_hwheel += ev.value,
                                    _ => {}
                                }
                            }
                            EV_SYN if captured => {
                                if rel_dx != 0 || rel_dy != 0 {
                                    let _ = pch_input_tx.send(InputDeviceEvent {
                                        r#type: InputDeviceType::KInputDeviceMouse as i32,
                                        keycode: 100,
                                        down: false,
                                        relative: Some(Vector {
                                            x: rel_dx as f32,
                                            y: rel_dy as f32,
                                            z: 0.0,
                                        }),
                                        absolute: None,
                                    });
                                    rel_dx = 0;
                                    rel_dy = 0;
                                }
                                if rel_wheel != 0 || rel_hwheel != 0 {
                                    let _ = pch_input_tx.send(InputDeviceEvent {
                                        r#type: InputDeviceType::KInputDeviceMouse as i32,
                                        keycode: 101,
                                        down: false,
                                        relative: Some(Vector {
                                            x: rel_hwheel as f32,
                                            y: rel_wheel as f32,
                                            z: 0.0,
                                        }),
                                        absolute: None,
                                    });
                                    rel_wheel = 0;
                                    rel_hwheel = 0;
                                }
                            }
                            _ => {}
                        }
                    }
                    if release_now {
                        rel_dx = 0;
                        rel_dy = 0;
                        rel_wheel = 0;
                        rel_hwheel = 0;
                        break;
                    }
                }

                if release_now {
                    ungrab_all(
                        &mut devices,
                        &mut captured,
                        &mut pending_grab,
                        &mut pressed_keys,
                        &mut pressed_buttons,
                    );
                    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
                        active: false,
                        show_cursor: false,
                    });
                    info!("{}", crate::i18n::tr("Evdev PCH released back to Linux desktop", "Evdev PCH 已释放回 Linux 桌面"));
                    continue;
                }

                // Engage grab once all hotkey keys are released so nothing sticks on the host desktop.
                if pending_grab
                    && !captured
                    && !left_ctrl_down
                    && !right_ctrl_down
                    && !left_alt_down
                    && !right_alt_down
                    && !p_down
                {
                    pending_grab = false;
                    let mut any_grabbed = false;
                    for d in devices.iter_mut() {
                        if d.set_grab(true) {
                            any_grabbed = true;
                        }
                    }
                    if any_grabbed {
                        captured = true;
                        let main_display_id = status
                            .read()
                            .ok()
                            .and_then(|s| {
                                s.displays
                                    .iter()
                                    .find(|d| d.main_display)
                                    .or_else(|| s.displays.first())
                                    .and_then(|d| d.display_id.parse::<u64>().ok())
                            })
                            .unwrap_or(1);
                        let _ = cmd_tx.send(TrackingControlCmd::SetPchRequest {
                            active: true,
                            display_id: main_display_id,
                            pos_x: 0.5,
                            pos_y: 0.5,
                        });
                        set_portal_status(
                            &status,
                            "Active (evdev fallback): cursor inside PICO HMD (Ctrl+Alt+P or Ctrl+Alt+Esc to return)",
                        );
                        info!(
                            "{}",
                            crate::i18n::tr(
                                "Evdev PCH grabbed -> cursor/keyboard forwarded to HMD",
                                "Evdev PCH 已捕获键鼠 -> 正在转发至头显"
                            )
                        );
                    } else {
                        warn!("{}", crate::i18n::tr("failed to EVIOCGRAB any evdev device", "无法通过 EVIOCGRAB 独占任何 evdev 设备"));
                    }
                }
            }
        }
    }

    ungrab_all(
        &mut devices,
        &mut captured,
        &mut pending_grab,
        &mut pressed_keys,
        &mut pressed_buttons,
    );
    let _ = cmd_tx.send(TrackingControlCmd::SetPchActive {
        active: false,
        show_cursor: false,
    });
    Ok(())
}
