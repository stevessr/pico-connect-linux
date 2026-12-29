//! Direct USB bulk transport for PICO headsets (`nusb` pure-Rust libusb alternative).
//!
//! Matches the exact 30-entry `kDefaultUsbDeviceDescriptorInfoList` extracted from
//! `ps_service::ServiceDetectorImpl::StartUsbServer()` in PICO Connect v20.6.7.8:
//! - Vendor 0x2D40 (PICO): PIDs 0x00B4..=0x00B7, 0x00C0..=0x00CB, 0x00CD..=0x00D8
//! - Vendor 0x05C6 (Qualcomm): PIDs 0x9101, 0x9102
//! - Vendor-specific CSP interface (class 0xFF, subclass 0xFF, protocol 0x00; fallback 0xFF)
//!   with bulk IN/OUT endpoints.

mod io;
mod tuning;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "linux")]
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

use self::io::open_pico_usb_bulk;
use super::TransportPacket;
use super::tcp::PeerSender;

/// Exact VID/PID table from `ServiceDetectorImpl::StartUsbServer()`.
pub const PICO_USB_DEVICES: &[(u16, u16)] = &[
    (0x2D40, 0x00C0),
    (0x2D40, 0x00C1),
    (0x2D40, 0x00C2),
    (0x2D40, 0x00C3),
    (0x2D40, 0x00C4),
    (0x2D40, 0x00C5),
    (0x2D40, 0x00C6),
    (0x2D40, 0x00C7),
    (0x2D40, 0x00C8),
    (0x2D40, 0x00C9),
    (0x2D40, 0x00CA),
    (0x2D40, 0x00CB),
    (0x2D40, 0x00CD),
    (0x2D40, 0x00CE),
    (0x2D40, 0x00CF),
    (0x2D40, 0x00D0),
    (0x2D40, 0x00D1),
    (0x2D40, 0x00D2),
    (0x2D40, 0x00D3),
    (0x2D40, 0x00D4),
    (0x2D40, 0x00D5),
    (0x2D40, 0x00D6),
    (0x2D40, 0x00D7),
    (0x2D40, 0x00D8),
    (0x2D40, 0x00B4),
    (0x2D40, 0x00B5),
    (0x2D40, 0x00B6),
    (0x2D40, 0x00B7),
    (0x05C6, 0x9101),
    (0x05C6, 0x9102),
];

pub fn is_pico_usb_device(vid: u16, pid: u16) -> bool {
    PICO_USB_DEVICES.contains(&(vid, pid))
}

#[cfg(target_os = "linux")]
fn open_usb_uevent_fd() -> std::io::Result<OwnedFd> {
    // SAFETY: plain socket/bind syscalls with initialized sockaddr_nl; fd ownership
    // is transferred immediately to OwnedFd on success.
    unsafe {
        let fd = libc::socket(
            libc::PF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let owned = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_nl = std::mem::zeroed();
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0;
        addr.nl_groups = 1; // kernel uevents
        if libc::bind(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        ) < 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(owned)
    }
}

#[cfg(target_os = "linux")]
fn uevent_mentions_usb(payload: &[u8]) -> bool {
    payload
        .split(|&b| b == 0 || b == b'\n')
        .any(|field| field == b"SUBSYSTEM=usb")
}

#[cfg(target_os = "linux")]
fn drain_usb_uevents(fd: std::os::fd::RawFd, buf: &mut [u8]) -> bool {
    let mut saw_usb = false;
    loop {
        // SAFETY: fd is a valid non-blocking netlink socket and buf is writable.
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_TRUNC) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN) => break,
                Some(libc::EINTR) => continue,
                Some(libc::ENOBUFS) => {
                    saw_usb = true;
                    break;
                }
                _ => break,
            }
        }
        let n = n as usize;
        if n == 0 {
            break;
        }
        if n > buf.len() || uevent_mentions_usb(&buf[..n]) {
            saw_usb = true;
        }
    }
    saw_usb
}

async fn scan_usb_devices(
    active_devices: &Arc<Mutex<HashSet<(u8, u8)>>>,
    new_conn_tx: &mpsc::Sender<(PeerSender, mpsc::Receiver<TransportPacket>)>,
    stop_rx: &watch::Receiver<bool>,
    clipboard_rx: &watch::Receiver<bool>,
) -> bool {
    let list_res = tokio::task::spawn_blocking(|| {
        nusb::list_devices().map(|iter| iter.collect::<Vec<_>>())
    })
    .await;
    match list_res {
        Ok(Ok(devices)) => {
            let mut seen = HashSet::new();
            for dev_info in devices {
                if !is_pico_usb_device(dev_info.vendor_id(), dev_info.product_id()) {
                    continue;
                }
                let key = (dev_info.bus_number(), dev_info.device_address());
                seen.insert(key);
                if !active_devices.lock().unwrap().insert(key) {
                    continue;
                }
                let label = format!(
                    "usb:{:04x}:{:04x}@{}:{}",
                    dev_info.vendor_id(),
                    dev_info.product_id(),
                    key.0,
                    key.1
                );
                match open_pico_usb_bulk(
                    &dev_info,
                    label.clone(),
                    key,
                    Arc::clone(active_devices),
                    stop_rx.clone(),
                    clipboard_rx.clone(),
                ) {
                    Ok((sender, rx)) => {
                        info!(device = %label, "{}", crate::i18n::tr("opened PICO USB bulk transport", "已打开 PICO USB 批量传输"));
                        if new_conn_tx.send((sender, rx)).await.is_err() {
                            return false;
                        }
                    }
                    Err(e) => {
                        active_devices.lock().unwrap().remove(&key);
                        debug!(device = %label, "{}", crate::tr_fmt!("USB open skipped: {e}", "已跳过打开 USB 设备：{e}"));
                    }
                }
            }
            active_devices.lock().unwrap().retain(|k| seen.contains(k));
        }
        Ok(Err(e)) => {
            debug!("{}", crate::tr_fmt!("USB enumerate failed: {e}", "枚举 USB 设备失败：{e}"));
        }
        Err(e) => {
            debug!("{}", crate::tr_fmt!("USB enumerate task join error: {e}", "等待 USB 枚举任务结束时出错：{e}"));
        }
    }
    true
}

/// Spawn a stoppable USB watcher that listens for USB uevents (with a 15s safety-net scan
/// and automatic fallback to 2s polling if netlink is unavailable).
pub fn spawn_usb_watcher(
    new_conn_tx: mpsc::Sender<(PeerSender, mpsc::Receiver<TransportPacket>)>,
    mut stop_rx: watch::Receiver<bool>,
    clipboard_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let active_devices = Arc::new(Mutex::new(HashSet::<(u8, u8)>::new()));
        if !scan_usb_devices(&active_devices, &new_conn_tx, &stop_rx, &clipboard_rx).await {
            return;
        }

        #[cfg(target_os = "linux")]
        let uevent_fd = match open_usb_uevent_fd()
            // SAFETY: OwnedFd stays owned by AsyncFd for the entire registration lifetime.
            .and_then(|fd| Ok(unsafe { AsyncFd::register(fd) }?))
        {
            Ok(fd) => Some(fd),
            Err(e) => {
                debug!("{}", crate::tr_fmt!("USB netlink uevent unavailable, falling back to 2s polling: {e}", "USB netlink uevent 不可用，回退到 2 秒轮询：{e}"));
                None
            }
        };
        #[cfg(not(target_os = "linux"))]
        let uevent_fd: Option<()> = None;

        if uevent_fd.is_none() {
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.reset();
            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            debug!("{}", crate::i18n::tr("USB watcher stopped", "USB 监听已停止"));
                            break;
                        }
                    }
                    _ = new_conn_tx.closed() => {
                        break;
                    }
                    _ = tick.tick() => {
                        if !scan_usb_devices(&active_devices, &new_conn_tx, &stop_rx, &clipboard_rx).await {
                            break;
                        }
                    }
                }
            }
            return;
        }

        #[cfg(target_os = "linux")]
        {
            let uevent_fd = uevent_fd.expect("checked is_some above");
            let mut uevent_buf = vec![0u8; 4096];
            let mut safety_tick = tokio::time::interval(Duration::from_secs(15));
            safety_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            safety_tick.reset();
            let mut pending_scan: Option<tokio::time::Instant> = None;

            loop {
                tokio::select! {
                    res = stop_rx.changed() => {
                        if res.is_err() || *stop_rx.borrow() {
                            debug!("{}", crate::i18n::tr("USB watcher stopped", "USB 监听已停止"));
                            break;
                        }
                    }
                    _ = new_conn_tx.closed() => {
                        break;
                    }
                    ready = uevent_fd.readable() => {
                        match ready {
                            Ok(mut guard) => {
                                let saw_usb = drain_usb_uevents(uevent_fd.get_ref().as_raw_fd(), &mut uevent_buf);
                                guard.clear_ready();
                                if saw_usb && pending_scan.is_none() {
                                    pending_scan = Some(tokio::time::Instant::now() + Duration::from_millis(120));
                                }
                            }
                            Err(e) => {
                                debug!("{}", crate::tr_fmt!("USB uevent wait error: {e}", "等待 USB uevent 失败：{e}"));
                                break;
                            }
                        }
                    }
                    _ = async {
                        match pending_scan {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        pending_scan = None;
                        if !scan_usb_devices(&active_devices, &new_conn_tx, &stop_rx, &clipboard_rx).await {
                            break;
                        }
                    }
                    _ = safety_tick.tick() => {
                        pending_scan = None;
                        if !scan_usb_devices(&active_devices, &new_conn_tx, &stop_rx, &clipboard_rx).await {
                            break;
                        }
                    }
                }
            }
        }
    });
}
