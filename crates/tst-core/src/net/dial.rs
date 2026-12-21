//! The addresses a caller checked and wants dialled, for the transports
//! whose settings take a dial list beside a URL (`connect_to`).
//!
//! A service that dials addresses its users name resolves the name, checks
//! every address, then gives the checked list to the transport, which dials
//! only those, in that order, at the URL's port. These helpers hold the one
//! rule every such transport applies before any socket exists.
//!
//! **Stability: Provisional** — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).

use std::net::{IpAddr, SocketAddr};

/// Whether `ip`, in canonical form (an IPv4-mapped IPv6 address read as
/// IPv4), names one host: it is not unspecified, multicast or the IPv4
/// broadcast address. A unicast datagram can come from such an address, and
/// a connection to it ends at one host.
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
#[must_use]
pub fn names_one_host(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let broadcast = matches!(ip, IpAddr::V4(v4) if v4.is_broadcast());
    !ip.is_unspecified() && !ip.is_multicast() && !broadcast
}

/// The socket addresses a dial list names at `port`: each address in
/// canonical form, in the given order.
///
/// # Errors
///
/// A text that says the list is empty, or that names its first address
/// that is no single host's ([`names_one_host`]).
///
/// **Stability: Provisional** — see the
/// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
pub fn checked_dial_addrs(addrs: &[IpAddr], port: u16) -> Result<Vec<SocketAddr>, String> {
    if addrs.is_empty() {
        return Err("the list of addresses to dial is empty".into());
    }
    addrs
        .iter()
        .map(|&ip| {
            if names_one_host(ip) {
                Ok(SocketAddr::new(ip.to_canonical(), port))
            } else {
                Err(format!(
                    "address to dial {ip} names no single host \
                     (unspecified, multicast or broadcast)"
                ))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    const NO_SINGLE_HOST: [&str; 8] = [
        "0.0.0.0",
        "::",
        "::ffff:0.0.0.0",
        "224.0.0.1",
        "ff02::1",
        "255.255.255.255",
        "::ffff:224.0.0.1",
        "::ffff:255.255.255.255",
    ];

    #[test]
    fn a_dial_list_is_canonical_and_keeps_its_order() {
        let got =
            checked_dial_addrs(&[ip("::1"), ip("::ffff:127.0.0.1"), ip("10.0.0.5")], 554).unwrap();
        let want: Vec<SocketAddr> = ["[::1]:554", "127.0.0.1:554", "10.0.0.5:554"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn an_empty_dial_list_is_refused() {
        let e = checked_dial_addrs(&[], 1).unwrap_err();
        assert!(e.contains("empty"), "{e}");
    }

    #[test]
    fn an_address_that_names_no_single_host_is_refused_by_name() {
        for bad in NO_SINGLE_HOST {
            assert!(!names_one_host(ip(bad)), "{bad}");
            let e = checked_dial_addrs(&[ip("127.0.0.1"), ip(bad)], 1).unwrap_err();
            assert!(e.contains(bad), "{bad}: {e}");
        }
        for good in ["127.0.0.1", "::1", "::ffff:10.0.0.5", "fe80::1"] {
            assert!(names_one_host(ip(good)), "{good}");
        }
    }
}
