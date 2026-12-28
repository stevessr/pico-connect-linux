use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PowerSupplyEntry {
    pub(super) kind: String,
    pub(super) scope: String,
    pub(super) online: Option<bool>,
}

pub(super) fn classify_ac_power(entries: &[PowerSupplyEntry]) -> bool {
    let mut has_system_battery = false;
    for e in entries {
        if e.scope.eq_ignore_ascii_case("Device") {
            continue;
        }
        if matches!(
            e.kind.as_str(),
            "Mains" | "USB" | "USB_DCP" | "USB_CDP" | "USB_ACA" | "USB_C" | "USB_PD" | "USB_PD_DRP"
        ) {
            if e.online == Some(true) {
                return true;
            }
        } else if e.kind.eq_ignore_ascii_case("Battery") {
            has_system_battery = true;
        }
    }
    !has_system_battery
}

pub(super) fn uevent_is_power_supply(payload: &[u8]) -> bool {
    payload.split(|&b| b == 0).any(|tok| tok == b"SUBSYSTEM=power_supply")
}

#[cfg(target_os = "linux")]
pub(super) fn read_host_ac_power_sysfs() -> bool {
    let Ok(rd) = std::fs::read_dir("/sys/class/power_supply") else {
        return true;
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let p = item.path();
        let kind = std::fs::read_to_string(p.join("type")).unwrap_or_default().trim().to_owned();
        if kind.is_empty() {
            continue;
        }
        let scope = std::fs::read_to_string(p.join("scope")).unwrap_or_default().trim().to_owned();
        let online = std::fs::read_to_string(p.join("online"))
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });
        entries.push(PowerSupplyEntry { kind, scope, online });
    }
    classify_ac_power(&entries)
}

#[cfg(target_os = "linux")]
pub(super) struct AcPowerCache {
    ac_online: Arc<std::sync::atomic::AtomicBool>,
    event_driven: bool,
    fallback: std::sync::Mutex<(Instant, bool)>,
}

#[cfg(target_os = "linux")]
pub(super) fn spawn_ac_power_uevent_watcher(ac_online: Arc<std::sync::atomic::AtomicBool>) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_KOBJECT_UEVENT,
        )
    };
    if fd < 0 {
        return false;
    }
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_pid = 0;
    addr.nl_groups = 1; // kernel uevents multicast group
    let rc = unsafe {
        libc::bind(
            sock.as_raw_fd(),
            (&addr as *const libc::sockaddr_nl).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return false;
    }
    // Use a dedicated daemon OS thread sleeping in blocking recv so it does not
    // depend on any particular tokio runtime lifetime (safe across multi-runtime tests).
    std::thread::Builder::new()
        .name("ac-power-uevent".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = unsafe { libc::recv(sock.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    // ENOBUFS can happen under heavy uevent bursts; refresh state defensively.
                    if err.raw_os_error() == Some(libc::ENOBUFS) {
                        ac_online.store(read_host_ac_power_sysfs(), Ordering::Release);
                        continue;
                    }
                    break;
                }
                if n > 0 && uevent_is_power_supply(&buf[..n as usize]) {
                    ac_online.store(read_host_ac_power_sysfs(), Ordering::Release);
                }
            }
        })
        .is_ok()
}

#[cfg(target_os = "linux")]
pub(super) fn host_ac_power_connected() -> bool {
    const FALLBACK_TTL: Duration = Duration::from_secs(15);
    static CACHE: std::sync::OnceLock<AcPowerCache> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        let initial = read_host_ac_power_sysfs();
        let ac_online = Arc::new(std::sync::atomic::AtomicBool::new(initial));
        let event_driven = spawn_ac_power_uevent_watcher(Arc::clone(&ac_online));
        AcPowerCache {
            ac_online,
            event_driven,
            fallback: std::sync::Mutex::new((Instant::now(), initial)),
        }
    });
    if cache.event_driven {
        return cache.ac_online.load(Ordering::Acquire);
    }
    let mut guard = cache.fallback.lock().unwrap();
    if guard.0.elapsed() >= FALLBACK_TTL {
        let val = read_host_ac_power_sysfs();
        *guard = (Instant::now(), val);
    }
    guard.1
}

#[cfg(not(target_os = "linux"))]
pub(super) fn host_ac_power_connected() -> bool {
    true
}

