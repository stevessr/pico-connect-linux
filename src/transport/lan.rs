use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::runtime::NetworkPriority;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanLinkInfo {
    pub interface: String,
    pub local_addr: SocketAddr,
    pub speed_mbps: Option<u32>,
    pub duplex: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanIpv4Interface {
    pub name: String,
    pub ifindex: u32,
    pub local_ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub is_wired: bool,
}

fn on_link(local: IpAddr, mask: IpAddr, peer: IpAddr) -> bool {
    match (local, mask, peer) {
        (IpAddr::V4(a), IpAddr::V4(m), IpAddr::V4(b)) => !m.is_unspecified() && a & m == b & m,
        (IpAddr::V6(a), IpAddr::V6(m), IpAddr::V6(b)) => !m.is_unspecified() && a & m == b & m,
        _ => false,
    }
}

fn ipv4_subnet_key(ip: Ipv4Addr, mask: Ipv4Addr) -> (Ipv4Addr, Ipv4Addr) {
    let net = Ipv4Addr::from(u32::from(ip) & u32::from(mask));
    (net, mask)
}

fn is_wired_name(name: &str) -> bool {
    let sys = std::path::Path::new("/sys/class/net").join(name);
    !sys.join("wireless").exists()
        && !sys.join("phy80211").exists()
        && std::fs::read_to_string(sys.join("type")).is_ok_and(|s| s.trim() == "1")
}

fn parse_link_speed_mbps(raw: &str) -> Option<u32> {
    let val: i64 = raw.trim().parse().ok()?;
    (val > 0 && val <= u32::MAX as i64).then_some(val as u32)
}

fn parse_duplex(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Some("full".to_owned()),
        "half" => Some("half".to_owned()),
        _ => None,
    }
}

fn wired_interfaces() -> impl Iterator<Item = if_addrs::Interface> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback() && is_wired_name(&i.name))
}

pub(crate) fn is_wired(local: Option<SocketAddr>) -> bool {
    local.is_some_and(|addr| wired_interfaces().any(|i| i.ip() == addr.ip().to_canonical()))
}

pub(crate) fn wired_link_info(local: Option<SocketAddr>) -> Option<LanLinkInfo> {
    let local_addr = local?;
    let canonical = local_addr.ip().to_canonical();
    let iface = wired_interfaces().find(|i| i.ip() == canonical)?;
    let sys = std::path::Path::new("/sys/class/net").join(&iface.name);
    let speed_mbps = std::fs::read_to_string(sys.join("speed"))
        .ok()
        .and_then(|s| parse_link_speed_mbps(&s));
    let duplex = std::fs::read_to_string(sys.join("duplex"))
        .ok()
        .and_then(|s| parse_duplex(&s));
    Some(LanLinkInfo {
        interface: iface.name,
        local_addr,
        speed_mbps,
        duplex,
    })
}

/// Enumerate active, non-loopback, non-point-to-point IPv4 broadcast interfaces.
pub(crate) fn collect_lan_ipv4_interfaces() -> Vec<LanIpv4Interface> {
    let mut out = Vec::new();
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                let flags = ifa.ifa_flags as i32;
                let is_up = (flags & libc::IFF_UP) != 0;
                let is_running = (flags & libc::IFF_RUNNING) != 0;
                let is_bcast = (flags & libc::IFF_BROADCAST) != 0;
                let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
                let is_p2p = (flags & libc::IFF_POINTOPOINT) != 0;
                if is_up
                    && is_running
                    && is_bcast
                    && !is_loopback
                    && !is_p2p
                    && !ifa.ifa_name.is_null()
                    && !ifa.ifa_addr.is_null()
                    && !ifa.ifa_netmask.is_null()
                    && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET
                    && (*ifa.ifa_netmask).sa_family as i32 == libc::AF_INET
                {
                    let local_sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let mask_sin = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                    let local_ip = Ipv4Addr::from(u32::from_be(local_sin.sin_addr.s_addr));
                    let netmask = Ipv4Addr::from(u32::from_be(mask_sin.sin_addr.s_addr));
                    let ifindex = libc::if_nametoindex(ifa.ifa_name);
                    if ifindex != 0
                        && !local_ip.is_unspecified()
                        && !local_ip.is_loopback()
                        && !netmask.is_unspecified()
                    {
                        let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                            .to_string_lossy()
                            .into_owned();
                        let entry = LanIpv4Interface {
                            is_wired: is_wired_name(&name),
                            name,
                            ifindex,
                            local_ip,
                            netmask,
                        };
                        if !out.contains(&entry) {
                            out.push(entry);
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    out
}

/// Select at most one IPv4 interface per subnet (VLAN) according to `priority`.
///
/// - `WiredOnly`: none (USB only; no network broadcasts).
/// - `WirelessOnly`: wireless interfaces only (falls back to wired LAN if the host has no Wi-Fi NIC).
/// - `WiredFirst`: one interface per subnet, preferring wired Ethernet over Wi-Fi.
/// - `WirelessFirst`: one interface per subnet, preferring Wi-Fi over wired Ethernet.
pub(crate) fn select_lan_interfaces(
    ifaces: &[LanIpv4Interface],
    priority: NetworkPriority,
) -> Vec<LanIpv4Interface> {
    if priority == NetworkPriority::WiredOnly {
        return Vec::new();
    }
    let has_wireless = ifaces.iter().any(|i| !i.is_wired);
    let restrict_wireless = priority == NetworkPriority::WirelessOnly && has_wireless;
    let prefer_wired = priority == NetworkPriority::WiredFirst;

    let mut chosen: BTreeMap<(Ipv4Addr, Ipv4Addr), &LanIpv4Interface> = BTreeMap::new();
    for iface in ifaces {
        if restrict_wireless && iface.is_wired {
            continue;
        }
        let key = ipv4_subnet_key(iface.local_ip, iface.netmask);
        let rank = (
            if prefer_wired { !iface.is_wired } else { iface.is_wired },
            iface.name.as_str(),
            iface.local_ip,
        );
        match chosen.get(&key) {
            Some(prev) => {
                let prev_rank = (
                    if prefer_wired { !prev.is_wired } else { prev.is_wired },
                    prev.name.as_str(),
                    prev.local_ip,
                );
                if rank < prev_rank {
                    chosen.insert(key, iface);
                }
            }
            None => {
                chosen.insert(key, iface);
            }
        }
    }
    chosen.into_values().cloned().collect()
}

/// Interfaces that are loopback, point-to-point (TUN/VPN), or lack broadcast support.
pub(crate) fn non_lan_interface_names() -> Vec<String> {
    let mut names = Vec::new();
    #[cfg(unix)]
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                if !ifa.ifa_name.is_null() {
                    let flags = ifa.ifa_flags as i32;
                    let is_loopback = (flags & libc::IFF_LOOPBACK) != 0;
                    let is_p2p = (flags & libc::IFF_POINTOPOINT) != 0;
                    let is_bcast = (flags & libc::IFF_BROADCAST) != 0;
                    if is_loopback || is_p2p || !is_bcast {
                        let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                            .to_string_lossy()
                            .into_owned();
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
        }
    }
    names
}

/// Return interface names that should be disabled in mDNS for the given `priority`.
/// Excludes non-LAN interfaces plus duplicate NICs sharing the same IPv4 subnet.
pub(crate) fn mdns_disabled_interfaces(priority: NetworkPriority) -> Vec<String> {
    let mut disabled = non_lan_interface_names();
    let lan = collect_lan_ipv4_interfaces();
    let selected = select_lan_interfaces(&lan, priority);
    for iface in &lan {
        if !selected.iter().any(|s| s.name == iface.name) && !disabled.contains(&iface.name) {
            disabled.push(iface.name.clone());
        }
    }
    disabled.sort();
    disabled
}

// Don't force unrelated destinations through an Ethernet default gateway.
pub(crate) fn interface_for(peer: SocketAddr) -> Option<String> {
    wired_interfaces().find_map(|i| {
        let mask = match &i.addr {
            if_addrs::IfAddr::V4(a) => IpAddr::V4(a.netmask),
            if_addrs::IfAddr::V6(a) => IpAddr::V6(a.netmask),
        };
        on_link(i.ip(), mask, peer.ip().to_canonical()).then_some(i.name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ifindex: u32, ip: &str, mask: &str, is_wired: bool) -> LanIpv4Interface {
        LanIpv4Interface {
            name: name.to_owned(),
            ifindex,
            local_ip: ip.parse().unwrap(),
            netmask: mask.parse().unwrap(),
            is_wired,
        }
    }

    #[test]
    fn lan_requires_matching_subnet_and_family() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let local = ip("192.168.2.10");
        let mask = ip("255.255.255.0");
        assert!(on_link(local, mask, ip("192.168.2.20")));
        assert!(!on_link(local, mask, ip("192.168.3.20")));
        assert!(!on_link(local, mask, ip("::1")));
        assert!(!on_link(local, ip("0.0.0.0"), ip("192.168.2.20")));
        assert!(on_link(
            ip("fd00::1"),
            ip("ffff:ffff:ffff:ffff::"),
            ip("fd00::2")
        ));
        assert!(!is_wired(Some("127.0.0.1:1234".parse().unwrap())));
        assert!(wired_link_info(Some("127.0.0.1:1234".parse().unwrap())).is_none());
    }

    #[test]
    fn parses_sysfs_speed_and_duplex() {
        assert_eq!(parse_link_speed_mbps("1000\n"), Some(1000));
        assert_eq!(parse_link_speed_mbps("2500"), Some(2500));
        assert_eq!(parse_link_speed_mbps("-1\n"), None);
        assert_eq!(parse_link_speed_mbps("0"), None);
        assert_eq!(parse_link_speed_mbps("unknown"), None);
        assert_eq!(parse_duplex("full\n"), Some("full".to_owned()));
        assert_eq!(parse_duplex("HALF"), Some("half".to_owned()));
        assert_eq!(parse_duplex("unknown"), None);
    }

    #[test]
    fn selects_one_interface_per_subnet_by_network_priority() {
        let same_vlan = [
            iface("wlan0", 4, "192.168.1.111", "255.255.255.0", false),
            iface("enp0s20f0u3", 6, "192.168.1.195", "255.255.255.0", true),
        ];
        let picked = |p| -> Vec<String> {
            select_lan_interfaces(&same_vlan, p)
                .into_iter()
                .map(|i| i.name)
                .collect()
        };
        assert_eq!(picked(NetworkPriority::WiredFirst), vec!["enp0s20f0u3"]);
        assert_eq!(picked(NetworkPriority::WirelessFirst), vec!["wlan0"]);
        assert_eq!(picked(NetworkPriority::WirelessOnly), vec!["wlan0"]);
        assert!(picked(NetworkPriority::WiredOnly).is_empty());

        let separate_vlans = [
            iface("wlan0", 4, "192.168.2.10", "255.255.255.0", false),
            iface("enp0s20f0u3", 6, "192.168.1.195", "255.255.255.0", true),
        ];
        let names = |p| -> Vec<String> {
            select_lan_interfaces(&separate_vlans, p)
                .into_iter()
                .map(|i| i.name)
                .collect()
        };
        assert_eq!(names(NetworkPriority::WiredFirst), vec!["enp0s20f0u3", "wlan0"]);
        assert_eq!(names(NetworkPriority::WirelessFirst), vec!["enp0s20f0u3", "wlan0"]);
        assert_eq!(names(NetworkPriority::WirelessOnly), vec!["wlan0"]);
        assert!(names(NetworkPriority::WiredOnly).is_empty());

        // Ethernet-only host in WirelessOnly mode still retains LAN discovery (USB disabled).
        let eth_only = [iface("eth0", 2, "192.168.1.10", "255.255.255.0", true)];
        assert_eq!(
            select_lan_interfaces(&eth_only, NetworkPriority::WirelessOnly)
                .into_iter()
                .map(|i| i.name)
                .collect::<Vec<_>>(),
            vec!["eth0"]
        );
    }
}
