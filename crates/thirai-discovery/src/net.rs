use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// Determines the local interface IP address the OS routes toward `target`.
///
/// Uses a non-sending UDP `connect()` so multi-homed hosts pick the IP on the same subnet as the receiver.
pub fn local_ip_for(target: IpAddr) -> Option<IpAddr> {
    let bind_addr: SocketAddr = match target {
        IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), 0),
    };
    let sock = UdpSocket::bind(bind_addr).ok()?;
    sock.connect(SocketAddr::new(target, 9)).ok()?;
    let local = sock.local_addr().ok()?.ip();
    if local.is_unspecified() {
        None
    } else {
        Some(local)
    }
}

/// Best-effort default LAN IPv4 address for web receiver URLs.
pub fn default_lan_ip() -> IpAddr {
    // RFC 5737 TEST-NET-1 or common private gateway probe (no packets sent).
    for probe in ["192.0.2.1", "10.255.255.254", "192.168.1.1"] {
        if let Ok(ip) = probe.parse::<IpAddr>()
            && let Some(local) = local_ip_for(ip)
            && !local.is_loopback()
        {
            return local;
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ip_for_loopback_is_loopback() {
        let ip = local_ip_for(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
}
