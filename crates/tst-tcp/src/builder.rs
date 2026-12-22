//! Builder types for [`TcpTransport`] and [`TcpListener`].

use std::net::IpAddr;
use std::time::Duration;

use crate::config::TcpConfig;
use crate::error::TcpError;
use crate::listener::TcpListener;
use crate::transport::TcpTransport;
use crate::url::TcpUrl;
use tst_core::url::UrlError;

/// Builder for caller-side [`TcpTransport`].
///
/// Construct via [`TcpTransportBuilder::from_url`], chain config methods,
/// then call [`build`](Self::build) to establish the connection.
///
/// # Example
///
/// ```no_run
/// # use tst_tcp::builder::TcpTransportBuilder;
/// # use std::time::Duration;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut b = TcpTransportBuilder::from_url("tcp://192.0.2.1:5000")?;
/// b.nodelay(true)
///     .keepalive(Duration::from_secs(30))
///     .rcvbuf(8 * 1024 * 1024);
/// let transport = b.build()?;
/// # Ok(())
/// # }
/// ```
#[must_use]
#[derive(Debug, Clone)]
pub struct TcpTransportBuilder {
    url: TcpUrl,
    config: TcpConfig,
}

impl TcpTransportBuilder {
    /// Create a builder from a `tcp://` or `tcps://` URL.
    ///
    /// # Errors
    ///
    /// Returns [`UrlError`] if the URL is malformed, or [`UrlError::Rejected`]
    /// if it carries `?listen=1` (listeners must use [`TcpListenerBuilder`]
    /// instead).
    pub fn from_url(url: &str) -> Result<Self, UrlError> {
        let url = TcpUrl::parse(url)?;
        if url.listen {
            return Err(UrlError::Rejected(
                "URL has ?listen=1 — use TcpListenerBuilder".into(),
            ));
        }
        let config = url.config.clone();
        Ok(Self { url, config })
    }

    /// Enable or disable TCP_NODELAY (Nagle's algorithm).
    ///
    /// `true` is typically preferred for low-latency streaming.
    /// Default (if not set): enabled (`Some(true)`, from `TcpConfig::default`).
    pub fn nodelay(&mut self, on: bool) -> &mut Self {
        self.config.nodelay = Some(on);
        self
    }

    /// Set SO_KEEPALIVE idle timeout.
    ///
    /// Enables TCP keepalive with the given idle duration.
    /// To disable keepalive, do not call this method (it defaults to disabled).
    /// Default (if not set): keepalive disabled.
    pub fn keepalive(&mut self, idle: Duration) -> &mut Self {
        self.config.keepalive = Some(idle);
        self
    }

    /// Set SO_RCVBUF socket buffer size in bytes.
    ///
    /// This controls the OS receive buffer. Larger values reduce packet loss
    /// under bursty traffic at the cost of memory.
    /// Default (if not set): OS-dependent.
    pub fn rcvbuf(&mut self, n: usize) -> &mut Self {
        self.config.rcvbuf = Some(n);
        self
    }

    /// Set SO_SNDBUF socket buffer size in bytes.
    ///
    /// This controls the OS send buffer. Larger values may improve throughput.
    /// Default (if not set): OS-dependent.
    pub fn sndbuf(&mut self, n: usize) -> &mut Self {
        self.config.sndbuf = Some(n);
        self
    }

    /// Set the maximum payload chunk size per `Transport::send_bytes` call.
    ///
    /// TCP is a bytestream; this is an upper bound on how much the crate
    /// accepts per single call. Larger values may reduce syscall overhead.
    /// Default: 64 KiB. Zero is refused by [`build`](Self::build).
    pub fn pkt_size(&mut self, n: usize) -> &mut Self {
        self.config.pkt_size = Some(n);
        self
    }

    /// Set the connection timeout (caller-side only).
    ///
    /// Applied per address dialled, resolved or given
    /// ([`Self::connect_to`]) — N addresses may take up to N× this value
    /// before the overall attempt fails.
    /// For `tcps://` the TLS handshake runs inside [`build`](Self::build) as
    /// well, with its own budget of this value after the TCP connect.
    /// Default: 10 seconds.
    pub fn connect_timeout(&mut self, t: Duration) -> &mut Self {
        self.config.connect_timeout = Some(t);
        self
    }

    /// Dial these addresses, and only these, in place of resolving the
    /// URL's host.
    ///
    /// For a service that dials addresses its users name: it resolves the
    /// host, checks every address, and gives the checked ones here, so the
    /// address checked is the address dialled. They are dialled in this
    /// order at the URL's port, each in canonical form (an IPv4-mapped IPv6
    /// address goes out over IPv4), with the whole
    /// [`connect_timeout`](Self::connect_timeout) each. When all of them
    /// fail the last connect error is returned; the host is never resolved.
    /// Every [`build`](Self::build) of this builder, or of a clone, dials
    /// the same list.
    ///
    /// For `tcps://` the URL's host stays the TLS server name and the name
    /// the certificate is checked against. A URL whose host is itself an IP
    /// literal may be given other addresses: they are dialled, and the
    /// certificate is checked against the URL's literal.
    ///
    /// [`build`](Self::build) refuses an empty list, and an address that is
    /// unspecified, multicast or broadcast. Default (if not set): the host
    /// is resolved. A URL cannot set it.
    ///
    /// **Stability: Provisional** — see the
    /// [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).
    pub fn connect_to(&mut self, addrs: &[IpAddr]) -> &mut Self {
        self.config.connect_to = Some(addrs.to_vec());
        self
    }

    /// The most the end of a sender may take in all: `finish()`, and in Rust
    /// `close()` and a drop. 1 s to 60 s (anything else is refused by
    /// [`build`](Self::build)); 5 s by default. Raise it for a receiver that
    /// is healthy but slow. Not applied yet
    /// (see [`TcpConfig::end_timeout`]).
    pub fn end_timeout(&mut self, t: Duration) -> &mut Self {
        self.config.end_timeout = Some(t);
        self
    }

    /// Establish the TCP connection with accumulated config.
    ///
    /// # Errors
    ///
    /// Returns [`TcpError`] if:
    /// - The [`connect_to`](Self::connect_to) list is empty or holds an
    ///   address that names no single host (`InvalidConfig`, before any
    ///   socket is opened).
    /// - The connection times out (`ConnectTimeout`) — for `tcps://` this
    ///   includes a TLS handshake that does not complete within
    ///   `connect_timeout` after the TCP connect.
    /// - The connection is refused or unreachable.
    /// - The TLS handshake fails (for `tcps://`: `Tls` for a certificate or
    ///   protocol failure, `Io` for a peer that closes mid-handshake). The
    ///   handshake completes inside `build`, so a returned transport is ready
    ///   for application data.
    /// - The TLS feature is disabled but the URL used `tcps://`.
    pub fn build(&self) -> Result<TcpTransport, TcpError> {
        TcpTransport::connect_with_config(&self.url, &self.config)
    }
}

/// Builder for [`TcpListener`].
///
/// Construct via [`TcpListenerBuilder::from_url`], optionally chain config methods,
/// then call [`build`](Self::build) to bind the listener socket.
///
/// # Example
///
/// ```no_run
/// # use tst_tcp::builder::TcpListenerBuilder;
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let listener = TcpListenerBuilder::from_url("tcp://0.0.0.0:5000?listen=1")?
///     .build()?;
/// # Ok(())
/// # }
/// ```
#[must_use]
#[derive(Debug, Clone)]
pub struct TcpListenerBuilder {
    url: TcpUrl,
    config: TcpConfig,
}

impl TcpListenerBuilder {
    /// Create a builder from a listener URL (`tcp://addr:port?listen=1` or
    /// `tcps://addr:port?listen=1&cert=...&key=...`).
    ///
    /// # Errors
    ///
    /// Returns [`UrlError`] if the URL is malformed or does not have
    /// `?listen=1` (callers must use [`TcpTransportBuilder`] instead).
    pub fn from_url(url: &str) -> Result<Self, UrlError> {
        let url = TcpUrl::parse(url)?;
        if !url.listen {
            return Err(UrlError::Rejected(
                "URL does not have ?listen=1 — use TcpTransportBuilder::from_url \
                 for caller-side"
                    .into(),
            ));
        }
        let config = url.config.clone();
        Ok(Self { url, config })
    }

    /// Set SO_RCVBUF for accepted connections.
    pub fn rcvbuf(&mut self, n: usize) -> &mut Self {
        self.config.rcvbuf = Some(n);
        self
    }

    /// Set SO_SNDBUF for accepted connections.
    pub fn sndbuf(&mut self, n: usize) -> &mut Self {
        self.config.sndbuf = Some(n);
        self
    }

    /// Set TCP_NODELAY for accepted connections.
    pub fn nodelay(&mut self, on: bool) -> &mut Self {
        self.config.nodelay = Some(on);
        self
    }

    /// Set the maximum payload chunk size for accepted connections.
    pub fn pkt_size(&mut self, n: usize) -> &mut Self {
        self.config.pkt_size = Some(n);
        self
    }

    /// The most the end of a sender may take in all: `finish()`, and in Rust
    /// `close()` and a drop. 1 s to 60 s (anything else is refused by
    /// [`build`](Self::build)); 5 s by default. Raise it for a receiver that
    /// is healthy but slow. For accepted connections. Not applied yet
    /// (see [`TcpConfig::end_timeout`]).
    pub fn end_timeout(&mut self, t: Duration) -> &mut Self {
        self.config.end_timeout = Some(t);
        self
    }

    /// Bind the listener socket.
    ///
    /// # Errors
    ///
    /// Returns [`TcpError`] if:
    /// - The port is already in use.
    /// - Insufficient permissions to bind.
    /// - TLS handshake setup fails (for `tcps://`).
    /// - The TLS feature is disabled but the URL used `tcps://`.
    pub fn build(&self) -> Result<TcpListener, TcpError> {
        self.config.check_pkt_size()?;
        let mut listener = TcpListener::from_parsed(&self.url)?;
        // Apply any builder-set config overrides.
        *listener.config_mut() = self.config.clone();
        Ok(listener)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_builder_chains() {
        let _b = TcpTransportBuilder::from_url("tcp://1.2.3.4:7001")
            .unwrap()
            .nodelay(true)
            .keepalive(Duration::from_secs(30))
            .rcvbuf(8 * 1024 * 1024)
            .pkt_size(65536);
    }

    #[test]
    fn listener_builder_chains() {
        let _b = TcpListenerBuilder::from_url("tcp://0.0.0.0:7001?listen=1")
            .unwrap()
            .nodelay(true)
            .rcvbuf(4 * 1024 * 1024)
            .sndbuf(4 * 1024 * 1024);
    }

    #[test]
    fn pkt_size_zero_is_refused_at_build() {
        // Refused before any connect or bind, so no peer is needed.
        let mut b = TcpTransportBuilder::from_url("tcp://127.0.0.1:1").unwrap();
        let refused = |r: Result<(), TcpError>| match r {
            Err(TcpError::InvalidConfig(m)) => m.contains("pkt_size"),
            _ => false,
        };
        assert!(refused(b.pkt_size(0).build().map(drop)));

        let mut l = TcpListenerBuilder::from_url("tcp://127.0.0.1:0?listen=1").unwrap();
        assert!(refused(l.pkt_size(0).build().map(drop)));

        let url = crate::url::TcpUrl::parse("tcp://127.0.0.1:1").unwrap();
        let cfg = TcpConfig {
            pkt_size: Some(0),
            ..TcpConfig::default()
        };
        assert!(refused(
            TcpTransport::connect_with_config(&url, &cfg).map(drop)
        ));
    }

    #[test]
    fn end_timeout_outside_its_range_is_refused_before_any_socket() {
        // Nothing listens on port 1: a dial would fail with `Io`.
        let refused = |r: Result<(), TcpError>| match r {
            Err(TcpError::InvalidConfig(m)) => m.contains("end_timeout"),
            _ => false,
        };
        for ms in [0, 999, 60_001] {
            let t = Duration::from_millis(ms);
            let mut b = TcpTransportBuilder::from_url("tcp://127.0.0.1:1").unwrap();
            assert!(refused(b.end_timeout(t).build().map(drop)), "{t:?}");
            let mut l = TcpListenerBuilder::from_url("tcp://127.0.0.1:0?listen=1").unwrap();
            assert!(refused(l.end_timeout(t).build().map(drop)), "{t:?}");
        }
        for s in [1, 60] {
            let mut l = TcpListenerBuilder::from_url("tcp://127.0.0.1:0?listen=1").unwrap();
            l.end_timeout(Duration::from_secs(s))
                .build()
                .expect("in range");
        }
    }

    #[test]
    fn caller_url_parse_error_propagates() {
        let err = TcpTransportBuilder::from_url("invalid://host");
        assert!(err.is_err());
    }

    #[test]
    fn listener_url_parse_error_propagates() {
        let err = TcpListenerBuilder::from_url("invalid://host");
        assert!(err.is_err());
    }

    #[test]
    fn from_url_refuses_a_listener_url() {
        let e = TcpTransportBuilder::from_url("tcp://127.0.0.1:5000?listen=1").unwrap_err();
        assert!(
            matches!(e, UrlError::Rejected(ref m) if m.contains("TcpListenerBuilder")),
            "{e:?}"
        );
    }

    #[test]
    fn listener_builder_rejects_url_missing_listen_flag() {
        // A caller-shaped URL (no ?listen=1) must be rejected here, at
        // from_url, matching this fn's own doc promise — not silently
        // coerced into a listener and not deferred to a confusing failure
        // inside build().
        let err = TcpListenerBuilder::from_url("tcp://0.0.0.0:5000").unwrap_err();
        assert!(
            matches!(&err, UrlError::Rejected(m) if m.starts_with("URL does not have ?listen=1"))
        );
    }

    #[test]
    fn ipv6_loopback_listener_builds() {
        // build() goes straight from the parsed TcpUrl to TcpListener::
        // from_parsed — no format-then-reparse round trip to bracket IPv6
        // literals for. Binds a real socket on IPv6 loopback -- "loopback"
        // in the name is what routes it into nextest.toml's serialized
        // `network` test-group instead of full parallel execution; it also
        // hard-fails in an environment without IPv6 loopback, same as its
        // network-group peers.
        let listener = TcpListenerBuilder::from_url("tcp://[::1]:0?listen=1")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(listener.local_addr().unwrap().ip().to_string(), "::1");
    }
}
