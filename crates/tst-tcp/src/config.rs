//! Socket configuration knobs for TCP transports.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

/// Per-transport socket and TLS settings.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TcpConfig {
    /// Whether to disable Nagle's algorithm (`TCP_NODELAY`).
    ///
    /// Defaults to `Some(true)` — Nagle is disabled by default because
    /// live-video transports are latency-sensitive and Nagle's coalescing
    /// adds measurable delay on small writes. Set to `Some(false)` or
    /// `nodelay=0` in the URL to re-enable Nagle when bulk throughput
    /// matters more than latency.
    pub nodelay: Option<bool>,
    /// SO_KEEPALIVE idle time. `None` = disabled.
    pub keepalive: Option<Duration>,
    /// SO_RCVBUF size in bytes.
    pub rcvbuf: Option<usize>,
    /// SO_SNDBUF size in bytes.
    pub sndbuf: Option<usize>,
    /// Connect timeout (caller-side only).
    ///
    /// Applied per address dialled, resolved or given
    /// ([`TcpConfig::connect_to`]) — N addresses may take up to N× this
    /// value before the connection attempt fails overall. For `tcps://` the
    /// TLS handshake runs inside the connect
    /// too, with its own budget of this value after the TCP connect; a
    /// handshake that does not complete in time is `ConnectTimeout`.
    /// Default: 10 s (see [`TcpConfig::connect_timeout_or_default`]).
    pub connect_timeout: Option<Duration>,
    /// Send-side payload chunk size; per-call max for `send_bytes`.
    /// Default 64 KiB (matches reasonable TCP send-buffer sizing). Zero is
    /// refused at connect, listener build and accept (plain and TLS).
    pub pkt_size: Option<usize>,
    /// The most the end of a sender may take in all: `finish()`, and in Rust
    /// `close()` and a drop. 1 s to 60 s, anything else is
    /// refused like a zero `pkt_size`. A receiver that is healthy but slow
    /// needs more than the default. Default: 5 s
    /// (see [`TcpConfig::end_timeout_or_default`]).
    ///
    /// Not applied yet: the value is checked and kept, and a TCP sender's
    /// end does not follow it.
    pub end_timeout: Option<Duration>,
    /// Server certificate, PEM (`tcps://` listener only).
    pub cert: Option<PathBuf>,
    /// Server private key, PEM (`tcps://` listener only).
    pub key: Option<PathBuf>,
    /// Trust anchors, PEM (`tcps://` caller only). `None` uses the system
    /// roots.
    pub ca: Option<PathBuf>,
    /// The addresses a caller dials in place of resolving the URL's host
    /// (see [`TcpTransportBuilder::connect_to`]; caller-side only, a
    /// [`TcpListener`] ignores it). `None` resolves the host. No URL key
    /// sets it.
    ///
    /// **Stability: Provisional.**
    ///
    /// [`TcpTransportBuilder::connect_to`]: crate::TcpTransportBuilder::connect_to
    /// [`TcpListener`]: crate::TcpListener
    pub connect_to: Option<Vec<IpAddr>>,
}

impl Default for TcpConfig {
    fn default() -> TcpConfig {
        Self {
            // Default TCP_NODELAY to true: live-video transports are latency-
            // sensitive; Nagle coalescing adds measurable delay on small writes.
            nodelay: Some(true),
            keepalive: None,
            rcvbuf: None,
            sndbuf: None,
            connect_timeout: None,
            pkt_size: None,
            end_timeout: None,
            cert: None,
            key: None,
            ca: None,
            connect_to: None,
        }
    }
}

impl TcpConfig {
    /// Default per-call payload limit. TCP is a bytestream, so this is
    /// just an upper bound on how much we accept per `send_bytes` call.
    pub const DEFAULT_PKT_SIZE: usize = 64 * 1024;

    pub fn pkt_size_or_default(&self) -> usize {
        self.pkt_size.unwrap_or(Self::DEFAULT_PKT_SIZE)
    }

    /// The values every open refuses before its socket: `pkt_size` 0 (a
    /// receiver would read into an empty buffer and report the stream closed
    /// at once, and every send would fail) and an `end_timeout` outside its
    /// range.
    pub(crate) fn check_values(&self) -> Result<(), crate::error::TcpError> {
        if self.pkt_size == Some(0) {
            return Err(crate::error::TcpError::InvalidConfig(
                "pkt_size must be positive".into(),
            ));
        }
        match self.end_timeout {
            Some(t) if !Self::END_TIMEOUT_RANGE.contains(&t) => {
                Err(crate::error::TcpError::InvalidConfig(format!(
                    "end_timeout must be 1 s to 60 s, got {t:?}"
                )))
            }
            _ => Ok(()),
        }
    }

    pub(crate) const END_TIMEOUT_RANGE: std::ops::RangeInclusive<Duration> =
        Duration::from_secs(1)..=Duration::from_secs(60);

    /// [`Self::end_timeout`], or 5 s where it is not set.
    pub fn end_timeout_or_default(&self) -> Duration {
        self.end_timeout.unwrap_or(Duration::from_secs(5))
    }

    /// Where [`Self::connect_to`] dials at `port`, checked; `None` when the
    /// URL's host is to be resolved.
    pub(crate) fn given_addrs(
        &self,
        port: u16,
    ) -> Result<Option<Vec<SocketAddr>>, crate::error::TcpError> {
        self.connect_to
            .as_deref()
            .map(|addrs| tst_core::net::dial::checked_dial_addrs(addrs, port))
            .transpose()
            .map_err(crate::error::TcpError::InvalidConfig)
    }

    pub fn connect_timeout_or_default(&self) -> Duration {
        self.connect_timeout.unwrap_or(Duration::from_secs(10))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sensible() {
        let cfg = TcpConfig::default();
        assert_eq!(cfg.pkt_size_or_default(), 64 * 1024);
        assert_eq!(cfg.connect_timeout_or_default(), Duration::from_secs(10));
        assert_eq!(cfg.end_timeout_or_default(), Duration::from_secs(5));
        // TCP_NODELAY is on by default for live-latency paths.
        assert_eq!(
            cfg.nodelay,
            Some(true),
            "nodelay must default to Some(true)"
        );
    }
}
