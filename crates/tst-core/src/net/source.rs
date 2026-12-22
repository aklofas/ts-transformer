use std::net::{IpAddr, Ipv4Addr};

/// Where a connection comes from, as a cap counts it: its IPv4 address, or
/// the /64 of its IPv6 address, the one network a host may take any of its
/// addresses from. An IPv4-mapped IPv6 address is its IPv4 address.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Source {
    V4(Ipv4Addr),
    V6(u64),
}

impl Source {
    pub fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(a) => Self::V4(a),
            IpAddr::V6(a) => match a.to_ipv4_mapped() {
                Some(a) => Self::V4(a),
                None => Self::V6((a.to_bits() >> 64) as u64),
            },
        }
    }
}
