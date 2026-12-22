# Send to an address a stranger named

> **When to use this:** Your service opens a connection to a host its users name (a push target, a relay, a camera to pull from), and it must not be talked into connecting to your own network.

> **Related:**
> - [Send MPEG-TS over TCP](/docs/cookbook/sending/tcp.md)
> - [Push to an RTSP server (ANNOUNCE / RECORD)](/docs/cookbook/sending/rtsp-push.md)
> - [Reconnect with `ManagedTransport`](/docs/cookbook/operations/managed-transport-reconnect.md)
> - [Troubleshooting: TCP / TLS](/docs/troubleshooting.md#tcp--tls-tcps)

A service that resolves a user's host name, checks the address and then opens
the URL looks the name up twice: once for the check and once for the dial.
Whoever runs the name's DNS server can answer the first lookup with a public
address and the second with `127.0.0.1` or `169.254.169.254`. The dial then
reaches a host the check never saw.

`connect_to` closes that gap. You give the transport the addresses you
checked; it dials those, in that order, and never looks the name up. The URL's
host stays the name: in an RTSP request, and for `tcps://` and `rtsps://` as
the TLS server name and the name the certificate is checked against.

| | `tcp://`, `tcps://` | RTSP client: play and push |
|---|---|---|
| Rust | `TcpTransportBuilder::connect_to` | `RtspClientBuilder::connect_to` |
| Python | `tcp.TransportBuilder.connect_to` | `rtp.RtspClientConfig(connect_to=…)` |
| Java | `tcp.Transport.open(url, connectTo)` | `RtspClientConfig.Builder.connectTo` |
| C | not available | `tst_rtsp_client_builder_connect_to` (play only: C has no push) |

There is no URL parameter for it: whoever writes the URL would then choose the
address.

## The five steps

1. **Take the parts, not the URL.** Ask the user for a host, a port and a
   path, or parse their URL and keep only those. A query you forward is a
   setting they control: `?ca=` names a file this process reads, and
   `?connect_timeout=` sets how long you wait.
2. **Resolve the host once.**
3. **Check the port and every address** the lookup returned, against the list
   below. Refuse the name when any of them fails.
4. **Give the checked addresses to `connect_to`.** Give a few, not all of a
   long list: TCP waits the whole `connect_timeout` (10 s by default) for each
   address that does not answer. The RTSP client shares one `connect_timeout`
   between them.
5. **Build the URL from the checked parts**, with the host name in it.

### What to refuse

Read each address in canonical form first: `::ffff:10.0.0.5` is `10.0.0.5`,
and it is dialled as that.

For IPv6, accept only `2000::/3`, the block public addresses are assigned
from, minus the forms in the table: a special range defined later is then
refused by default. IPv4 has no such block, so there the table is the check.

| Networks | What they are |
|---|---|
| `0.0.0.0/8`, `127.0.0.0/8`, `::1` | this host (`0.0.0.0` reaches loopback on Linux) |
| `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`, `fec0::/10` | private networks (`fec0::/10` is the older, site-local form) |
| `169.254.0.0/16`, `fe80::/10` | link-local, with the cloud metadata address `169.254.169.254` |
| `100.64.0.0/10` | carrier-grade NAT, also used inside clouds and VPNs |
| `192.0.0.0/24`, `198.18.0.0/15` | protocol assignments and benchmark networks, never a public host |
| `64:ff9b::/96`, `64:ff9b:1::/48`, `::/96`, `::ffff:0:0:0/96`, `2002::/16`, `2001::/32` | IPv6 forms that carry an IPv4 address: NAT64, IPv4-compatible, IPv4-translated, 6to4, Teredo |
| `224.0.0.0/4`, `240.0.0.0/4`, `ff00::/8` | multicast, reserved and broadcast |
| your own addresses that look public | a service of yours that trusts its own network; a cloud may also serve its own hosts from an address that looks public, so read your provider's list |

`connect_to` itself refuses only an empty list and an address that names no
single host (unspecified, multicast or broadcast). It takes `127.0.0.1` and
`10.0.0.5`: which hosts are off limits is your decision. Do not rely on a
language's "is private" test alone: Python's `is_private` says no for
`64:ff9b::7f00:1`, which a NAT64 gateway reads as `127.0.0.1`.

## Rust

```rust,no_run
use std::net::{IpAddr, ToSocketAddrs};
use tst_rtp::{PushDescription, RtspClientBuilder, RtspPush};
use tst_tcp::TcpTransportBuilder;

// Add your own addresses that look public, and your cloud's.
const REFUSED: &[(&str, u32)] = &[
    ("0.0.0.0", 8), ("10.0.0.0", 8), ("100.64.0.0", 10), ("127.0.0.0", 8),
    ("169.254.0.0", 16), ("172.16.0.0", 12), ("192.0.0.0", 24),
    ("192.168.0.0", 16), ("198.18.0.0", 15), ("224.0.0.0", 4), ("240.0.0.0", 4),
    // The two forms inside PUBLIC_V6; the table's others are outside it.
    ("2001::", 32), ("2002::", 16),
];
const PUBLIC_V6: (&str, u32) = ("2000::", 3);

fn is_in(ip: IpAddr, (net, bits): (&str, u32)) -> bool {
    let same = match (ip, net.parse().expect("a literal of the table")) {
        (IpAddr::V4(a), IpAddr::V4(n)) => (a.to_bits() ^ n.to_bits()).leading_zeros(),
        (IpAddr::V6(a), IpAddr::V6(n)) => (a.to_bits() ^ n.to_bits()).leading_zeros(),
        _ => return false,
    };
    same >= bits
}

fn refused(ip: IpAddr) -> bool {
    (ip.is_ipv6() && !is_in(ip, PUBLIC_V6)) || REFUSED.iter().any(|&net| is_in(ip, net))
}

/// Resolve `host` once and return at most four addresses, all checked.
fn checked_addrs(host: &str, port: u16) -> Result<Vec<IpAddr>, Box<dyn std::error::Error>> {
    // A name, so that it cannot bring a path, a query or userinfo into the URL.
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        return Err("not a host name".into());
    }
    if port < 1024 && port != 554 {
        return Err("port not allowed".into());
    }
    let mut addrs: Vec<IpAddr> = Vec::new();
    for found in (host, port).to_socket_addrs()? {
        // Canonical first: an IPv4-mapped address is dialled as IPv4.
        let ip = found.ip().to_canonical();
        if refused(ip) {
            return Err("address not allowed".into());
        }
        if !addrs.contains(&ip) {
            addrs.push(ip);
        }
    }
    addrs.truncate(4);
    Ok(addrs)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (host, port) = ("relay.example.com", 7001); // from the user
    let checked = checked_addrs(host, port)?;

    // MPEG-TS over TLS: dials `checked`, verifies the certificate for `host`.
    let mut builder = TcpTransportBuilder::from_url(&format!("tcps://{host}:{port}"))?;
    builder.connect_to(&checked);
    let tcp = builder.build()?;

    // An RTSP push: the requests name `host`, the connection goes to `checked`.
    let builder = RtspClientBuilder::new(&format!("rtsp://{host}:{port}/cam"))?
        .connect_to(&checked);
    let push = RtspPush::connect(builder, &PushDescription::Mp2t)?;
    drop((tcp, push));
    Ok(())
}
```

**Reconnecting.** A `ManagedTransport` factory that opens the URL again would
look the name up again. Move the `TcpTransportBuilder` into the factory and
call `build()` on it: every attempt dials the same list. An
`RtspClientBuilder` is consumed by its connect, so make a new one in the
factory with the same `connect_to`. To pick up a changed DNS record, run the
whole check again and make a new sender.

## Python

`connect_to` takes `ipaddress` objects. Text raises `TypeError`: give it the
object you checked, not a spelling that would be parsed a second time.

```python
import ipaddress
import re
import socket

from tstrans import tcp
from tstrans.rtp import PushDescription, RtspClient, RtspClientConfig

# Add your own addresses that look public, and your cloud's.
REFUSED = [ipaddress.ip_network(n) for n in (
    "0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8",
    "169.254.0.0/16", "172.16.0.0/12", "192.0.0.0/24",
    "192.168.0.0/16", "198.18.0.0/15", "224.0.0.0/4", "240.0.0.0/4",
    # The two forms inside PUBLIC_V6; the table's others are outside it.
    "2001::/32", "2002::/16",
)]
PUBLIC_V6 = ipaddress.ip_network("2000::/3")


def refused(ip) -> bool:
    return (ip.version == 6 and ip not in PUBLIC_V6) or any(ip in net for net in REFUSED)


def checked_addrs(host: str, port: int) -> list:
    """Resolve `host` once and return at most four addresses, all checked."""
    # A name, so that it cannot bring a path, a query or userinfo into the URL.
    if not re.fullmatch(r"[A-Za-z0-9.-]+", host):
        raise ValueError("not a host name")
    if port < 1024 and port != 554:
        raise ValueError("port not allowed")
    addrs = []
    for *_, sockaddr in socket.getaddrinfo(host, port, type=socket.SOCK_STREAM):
        ip = ipaddress.ip_address(sockaddr[0])
        # Canonical first: an IPv4-mapped address is dialled as IPv4.
        ip = getattr(ip, "ipv4_mapped", None) or ip
        if refused(ip):
            raise ValueError("address not allowed")
        if ip not in addrs:
            addrs.append(ip)
    return addrs[:4]


host, port = "relay.example.com", 7001  # from the user
checked = checked_addrs(host, port)

# MPEG-TS over TLS: dials `checked`, verifies the certificate for `host`.
conn = tcp.Transport.builder().url(f"tcps://{host}:{port}").connect_to(checked).build()

# An RTSP push: the requests name `host`, the connection goes to `checked`.
cfg = RtspClientConfig(f"rtsp://{host}:{port}/cam", connect_to=checked)
push = RtspClient.push(cfg, PushDescription.mp2t())
```

## Java

`check` stands for your own check, with the same list as above.
`InetAddress.getAllByName` returns an IPv4-mapped address as an
`Inet4Address`, so what it returns is already in canonical form.

```java
List<InetAddress> checked = check(InetAddress.getAllByName(host), port);

// MPEG-TS over TLS: dials `checked`, verifies the certificate for `host`.
Sender tx = Transport.open("tcps://" + host + ":" + port, checked).intoSender();

// An RTSP push: the requests name `host`, the connection goes to `checked`.
RtspClientConfig cfg = RtspClientConfig.builder("rtsp://" + host + ":" + port + "/cam")
    .connectTo(checked)
    .build();
RtspPushSession push = RtspClient.push(cfg, PushDescription.mp2t());
```

## C

The RTSP client that plays. The entries are address literals, at best the
`inet_ntop` output of the addresses you checked.

```c
const char *checked[] = {"198.51.100.7", "2001:db8::7"};
tst_rtsp_client_builder_t *b = tst_rtsp_client_builder_new("rtsp://cam.example.com/live");
if (!b || tst_rtsp_client_builder_connect_to(b, checked, 2) != 0) {
    fprintf(stderr, "%s\n", tst_get_last_error_str());
    tst_rtsp_client_builder_free(b);
    return 1;
}
TstRtspSession *session = tst_rtsp_client_builder_connect(b); /* frees b */
```

## What it does not do

- **It does not follow a redirect.** An RTSP server can answer or end a
  session with a new address. The client reports it and stays where it is. If
  you follow one, the new host goes through all five steps again.
- **It does not make TLS prove more than it does.** The certificate is checked
  against the name the user wrote. It shows that the far end holds a
  certificate for that name, not that the host is one you want to reach: the
  address check is what does that.
- **It does not limit what the far end sends or how much you send it.**

An RTSP client given addresses also goes nowhere the server's replies point. A
host name in a SETUP reply's `source=` is not looked up (the media is taken
from the address dialled), and a reply that moves the media to a multicast
group fails the setup.
