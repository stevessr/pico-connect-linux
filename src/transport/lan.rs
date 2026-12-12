use std::net::{IpAddr, SocketAddr};

fn on_link(local: IpAddr, mask: IpAddr, peer: IpAddr) -> bool {
    match (local, mask, peer) {
        (IpAddr::V4(a), IpAddr::V4(m), IpAddr::V4(b)) => !m.is_unspecified() && a & m == b & m,
        (IpAddr::V6(a), IpAddr::V6(m), IpAddr::V6(b)) => !m.is_unspecified() && a & m == b & m,
        _ => false,
    }
}

fn wired_interfaces() -> impl Iterator<Item = if_addrs::Interface> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| {
            let sys = std::path::Path::new("/sys/class/net").join(&i.name);
            !i.is_loopback()
                && !sys.join("wireless").exists()
                && !sys.join("phy80211").exists()
                && std::fs::read_to_string(sys.join("type")).is_ok_and(|s| s.trim() == "1")
        })
}

pub(crate) fn is_wired(local: Option<SocketAddr>) -> bool {
    local.is_some_and(|addr| wired_interfaces().any(|i| i.ip() == addr.ip().to_canonical()))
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
    }
}
