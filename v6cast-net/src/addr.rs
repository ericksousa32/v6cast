//! IPv4 inside an IPv6 socket.
//!
//! Every socket is IPv6 and dual-stack: it also sends and receives IPv4,
//! which it sees as IPv4-mapped IPv6 addresses (`::ffff:192.0.2.7`). So the
//! rest of the code keeps one address type, [`SocketAddrV6`], and an IPv4
//! host (on a VPN such as Radmin or Hamachi, or a local network) is reached
//! through its mapped address. These helpers convert at the edges: what the
//! user types or reads is the plain IPv4 form.

use std::net::{IpAddr, SocketAddr, SocketAddrV6};

/// `addr` as the socket address a dual-stack socket uses: IPv4 mapped.
pub fn to_mapped(addr: SocketAddr) -> SocketAddrV6 {
    match addr {
        SocketAddr::V6(v6) => v6,
        SocketAddr::V4(v4) => SocketAddrV6::new(v4.ip().to_ipv6_mapped(), v4.port(), 0, 0),
    }
}

/// `addr` as people write it: an IPv4-mapped address in its IPv4 form.
pub fn unmapped(addr: SocketAddrV6) -> SocketAddr {
    SocketAddr::new(unmapped_ip(*addr.ip()), addr.port())
}

/// `ip` as people write it: an IPv4-mapped address in its IPv4 form.
pub fn unmapped_ip(ip: std::net::Ipv6Addr) -> IpAddr {
    ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_goes_in_mapped_and_comes_out_plain() {
        let v4: SocketAddr = "192.0.2.7:47600".parse().unwrap();
        let mapped = to_mapped(v4);
        assert_eq!(mapped.to_string(), "[::ffff:192.0.2.7]:47600");
        assert_eq!(unmapped(mapped), v4);
        let v6: SocketAddr = "[2001:db8::1]:47600".parse().unwrap();
        assert_eq!(unmapped(to_mapped(v6)), v6);
    }
}
