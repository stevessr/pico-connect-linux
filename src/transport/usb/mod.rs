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

/// Spawn a stoppable USB watcher that polls for attached PICO headsets and emits connected transports.
pub fn spawn_usb_watcher(
    new_conn_tx: mpsc::Sender<(PeerSender, mpsc::Receiver<TransportPacket>)>,
    mut stop_rx: watch::Receiver<bool>,
    clipboard_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let active_devices = Arc::new(Mutex::new(HashSet::<(u8, u8)>::new()));
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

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
                                    Arc::clone(&active_devices),
                                    stop_rx.clone(),
                                    clipboard_rx.clone(),
                                ) {
                                    Ok((sender, rx)) => {
                                        info!(device = %label, "{}", crate::i18n::tr("opened PICO USB bulk transport", "已打开 PICO USB 批量传输"));
                                        if new_conn_tx.send((sender, rx)).await.is_err() {
                                            return;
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
                }
            }
        }
    });
}
