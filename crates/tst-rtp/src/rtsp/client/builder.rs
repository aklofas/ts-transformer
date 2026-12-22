//! Fluent builder for [`RtspClient`]: auth credentials, keepalive and
//! timeout overrides, TLS roots.
//!
//! **Stability: Stable**, except [`RtspMediaSource`],
//! [`RtspClientBuilder::media_source`] and
//! [`RtspClientBuilder::connect_to`], which are Provisional — see the
//! [API stability reference](https://github.com/aklofas/ts-transformer/blob/main/docs/reference/api-stability.md).

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use tst_core::net::dial::{checked_dial_addrs, names_one_host};

use crate::error::RtspError;
use crate::rtsp::auth::AuthSchemes;
use crate::rtsp::client::{ConnectParams, RtspClient};
use crate::rtsp::message::validate_header_field;
use crate::rtsp::transport_negotiation::even_rtp_ports;
use crate::url::{RtspTransportPref, RtspUrl, RtspVersion};

/// Which senders an RTSP session over UDP takes its media from, set with
/// [`RtspClientBuilder::media_source`].
///
/// A datagram that comes from another address is dropped and counted in
/// [`RtpStats::source_rejected`](crate::RtpStats::source_rejected); the
/// address is compared, never the port. UDP does not prove who sent a
/// datagram: a packet that claims the expected address is taken, so this
/// keeps other hosts' media out but is no defence against a spoofed
/// sender. A session over TCP-interleaved is not affected (its media comes
/// on the control connection).
///
/// With [`Self::SetupReply`] or [`Self::Ip`] the session's MPEG-TS
/// receiver also takes one SSRC at a time from those addresses. After each
/// PLAY a new one takes over at once only when its packet's sequence
/// number is in a small window from the `seq=` the PLAY reply's
/// `RTP-Info` names for the stream (RFC 2326 §12.33), so another stream
/// from the server's address (an earlier session still aimed at the port
/// pair) cannot take the session at a resume; a reply without `seq=` lets
/// none take over before the held one's quiet second (see
/// [`RtpStats::ssrc_rejected`](crate::RtpStats::ssrc_rejected)). With
/// [`Self::SetupReply`] a SETUP reply's `ssrc=` (RFC 2326 §12.39) is the
/// only SSRC it takes; with [`Self::Any`] it takes every SSRC from every
/// address.
///
/// With [`Self::SetupReply`] or [`Self::Ip`] neither the MPEG-TS receiver
/// nor the H.264 receiver of the session takes anything before the
/// client's first PLAY (RFC 2326: a server sends media after PLAY): a
/// packet that comes earlier is dropped and counted in
/// [`RtpStats::ssrc_rejected`](crate::RtpStats::ssrc_rejected), and a
/// stream seen then (an earlier session still aimed at the port pair) is
/// not taken by the MPEG-TS receiver in the second after a PLAY.
///
/// **Stability: Provisional.**
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum RtspMediaSource {
    /// The RTSP server's own address (the control connection's peer) and
    /// the address the SETUP reply's `source=` names: both are the
    /// server's as far as the client can know (a server behind NAT or a
    /// container's port mapping may name its private address); an IPv6
    /// address may be in brackets, and a `:port` after the address is not
    /// read. A `source=` that names no sender of the session (an
    /// unspecified, multicast or broadcast address, or one of the other
    /// address family than the control connection) is ignored, and the
    /// server's own address is the one taken. A host name is resolved
    /// once, at SETUP, and its first address in the control connection's
    /// family is taken; a name that gives none by the request's deadline
    /// (or 5 s after the reply) is ignored with one `warn` log line, and
    /// the server's own address is the one taken. A cancel fired while the
    /// name resolves still ends the SETUP with [`RtspError::LocalCancel`].
    /// A client given the addresses to dial
    /// ([`RtspClientBuilder::connect_to`]) does not resolve the name: it
    /// takes the server's own address alone.
    /// The default.
    #[default]
    SetupReply,
    /// Only this address, whatever the SETUP reply says.
    /// [`RtspClientBuilder::connect`] refuses one no datagram can come
    /// from: an unspecified, multicast or broadcast address.
    Ip(IpAddr),
    /// Any sender, as before this setting existed: the way back for a
    /// server whose media comes from neither its own address nor the one
    /// its SETUP reply names.
    Any,
}

impl RtspMediaSource {
    /// Whether [`RtspClientBuilder::connect`] takes this setting: an
    /// [`Self::Ip`] address must be one a datagram can come from (not
    /// unspecified, multicast or broadcast; an IPv4-mapped address is read
    /// as IPv4). The bindings refuse such a value where it is set, by this
    /// rule.
    #[doc(hidden)]
    pub fn is_usable(&self) -> bool {
        match self {
            Self::Ip(ip) => names_one_host(*ip),
            Self::SetupReply | Self::Any => true,
        }
    }
}

/// Fluent builder for [`RtspClient`] with extended options (auth
/// credentials, keepalive overrides, TLS roots, timeouts).
///
/// Unlike [`RtspClient::connect`] / [`RtspClient::connect_with`] which
/// take just a URL, this builder lets callers pass credentials and
/// keepalive policy without re-encoding them into the URL query string.
///
/// The builder's [`Self::connect`] starts the keepalive pings on the
/// client's thread unless [`Self::no_auto_keepalive`] is set.
#[must_use]
pub struct RtspClientBuilder {
    url: RtspUrl,
    username: Option<String>,
    password: Option<SecretString>,
    auth_schemes: AuthSchemes,
    no_auto_keepalive: bool,
    keepalive_interval_override: Option<Duration>,
    connect_timeout: Duration,
    read_timeout: Duration,
    request_timeout: Option<Duration>,
    user_agent: String,
    media_source: RtspMediaSource,
    udp_port_range: Option<(u16, u16)>,
    sndbuf: Option<usize>,
    connect_to: Option<Vec<IpAddr>>,
    undelivered_timeout: Duration,
    #[cfg(feature = "tls")]
    tls_root_certs: Option<rustls::RootCertStore>,
    #[cfg(test)]
    socket_probe: Option<std::sync::mpsc::Sender<std::net::TcpStream>>,
    #[cfg(test)]
    pub(crate) drop_gate: Option<(std::sync::mpsc::Sender<bool>, std::sync::mpsc::Receiver<()>)>,
    #[cfg(test)]
    write_stall: Option<Duration>,
    #[cfg(test)]
    pub(crate) done_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<bool>)>,
    #[cfg(test)]
    pub(crate) tail_places: Option<super::driver::TailPlaces>,
}

impl RtspClientBuilder {
    /// New builder for `url`. URL-embedded credentials
    /// (`rtsp://user:pass@host/...`) are picked up as defaults; call
    /// [`Self::auth`] to override. A user name without a password
    /// (`rtsp://user@host/...`) answers a challenge with an empty password,
    /// as `rtsp://user:@host/...` does; an empty user name sends no
    /// credentials.
    ///
    /// # Errors
    ///
    /// - [`RtspError::Url`] if the URL cannot be parsed.
    pub fn new(url: &str) -> Result<Self, RtspError> {
        Ok(Self::from_url(RtspUrl::parse(url)?))
    }

    /// Builder for an already parsed URL; URL userinfo becomes the default
    /// credentials, which [`Self::auth`] overrides (a user name without a
    /// password answers with an empty one, see [`Self::new`]). Every query
    /// option the URL carries (`?transport=`, `?rtsp_version=`,
    /// `?tcp_keepalive=`, `?recv_timeout=`) is kept, so a caller holding an
    /// [`RtspUrl`] need not render it back to a string first.
    pub fn from_url(url: RtspUrl) -> Self {
        let username = url.username.clone();
        let password = url.password.clone();
        Self {
            url,
            username,
            password,
            auth_schemes: AuthSchemes::default(),
            no_auto_keepalive: false,
            keepalive_interval_override: None,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_millis(100),
            request_timeout: Some(Duration::from_secs(10)),
            user_agent: "tst-rtp/0.1".into(),
            media_source: RtspMediaSource::default(),
            udp_port_range: None,
            sndbuf: None,
            connect_to: None,
            undelivered_timeout: super::UNDELIVERED_TIMEOUT,
            #[cfg(feature = "tls")]
            tls_root_certs: None,
            #[cfg(test)]
            socket_probe: None,
            #[cfg(test)]
            drop_gate: None,
            #[cfg(test)]
            write_stall: None,
            #[cfg(test)]
            done_gate: None,
            #[cfg(test)]
            tail_places: None,
        }
    }

    /// Disable the automatic keepalive pings. Default `false`
    /// (i.e., auto-keepalive is on).
    pub fn no_auto_keepalive(mut self, disabled: bool) -> Self {
        self.no_auto_keepalive = disabled;
        self
    }

    /// Override the keepalive interval. Default: `session_timeout / 2`
    /// as derived from the server's `Session: ...;timeout=N` header
    /// (starting from the 60 s RFC default, retuned when SETUP learns
    /// the advertised value). An explicit override pins the cadence —
    /// the SETUP retune never clobbers it.
    pub fn keepalive_interval(mut self, t: Duration) -> Self {
        self.keepalive_interval_override = Some(t);
        self
    }

    /// Enable OS-level TCP `SO_KEEPALIVE` on the control socket with the
    /// given idle time. The kernel then probes an idle connection, so a
    /// peer that died without FIN/RST (e.g. a hard-power-cycled camera)
    /// eventually errors the socket instead of leaving it silently open.
    /// Probe cadence and count after the idle time are the OS defaults.
    ///
    /// Distinct from [`Self::keepalive_interval`], which paces the
    /// RTSP-level keepalive pinger. Equivalent to the `?tcp_keepalive=N`
    /// URL query key (seconds). Default: disabled (OS default).
    pub fn tcp_keepalive(mut self, idle: Duration) -> Self {
        self.url.tcp_keepalive = Some(idle);
        self
    }

    /// Provide explicit credentials. Overrides anything parsed from
    /// the URL's userinfo component. The password may be empty; an empty
    /// `username` sends no credentials. A URL user name without a password
    /// already answers with an empty one, so this call is not needed for it.
    ///
    /// # Example
    /// ```
    /// use tst_rtp::{RtspClientBuilder, SecretString};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let builder = RtspClientBuilder::new("rtsp://127.0.0.1:8554/live")?
    ///     .auth("admin", SecretString::new("hunter2".into()));
    /// # let _ = builder;
    /// # Ok(())
    /// # }
    /// ```
    pub fn auth(mut self, username: impl Into<String>, password: SecretString) -> Self {
        self.username = Some(username.into());
        self.password = Some(password);
        self
    }

    /// Restrict which `WWW-Authenticate` schemes the client answers.
    /// Default [`AuthSchemes::Automatic`] (Digest when offered, else Basic).
    /// [`AuthSchemes::DigestOnly`] never sends the password in Basic form:
    /// a challenge without Digest fails with
    /// [`RtspError::AuthUnsupported`], so a
    /// plaintext `rtsp://` endpoint or an on-path party cannot downgrade the
    /// client to Basic.
    pub fn auth_schemes(mut self, schemes: AuthSchemes) -> Self {
        self.auth_schemes = schemes;
        self
    }

    /// Set the SETUP transport preference, overriding the URL's
    /// `?transport=` query when both are present. Equivalent to
    /// `?transport=tcp|udp` but self-documenting — no URL string editing
    /// required. This isn't only a "force": passing
    /// [`RtspTransportPref::PreferUdp`] here overrides a URL query back to
    /// the try-UDP-then-fall-back-to-TCP behavior too, on `rtsps://` as well
    /// (where the URL's default is TCP-interleaved).
    pub fn transport_preference(mut self, pref: RtspTransportPref) -> Self {
        self.url.transport_preference = pref;
        self
    }

    /// Set the RTSP version written on request lines, overriding the URL's
    /// `?rtsp_version=` query when both are present. Default
    /// [`RtspVersion::V1_0`].
    pub fn rtsp_version(mut self, version: RtspVersion) -> Self {
        self.url.rtsp_version = version;
        self
    }

    /// Which senders a session over UDP takes its media from. Default
    /// [`RtspMediaSource::SetupReply`]: the RTSP server's own address and
    /// the one the SETUP reply's `source=` names. [`RtspMediaSource::Any`]
    /// takes every sender's, for a server whose media comes from neither;
    /// [`RtspMediaSource::Ip`] names the address
    /// ([`Self::connect`] refuses one no datagram can come from). A session
    /// over TCP-interleaved is not affected.
    ///
    /// A host name `source=` is resolved on a helper thread; when the
    /// SETUP stops waiting for it (its deadline, a cancel), that thread
    /// lives on until the system resolver returns, which cannot be
    /// cancelled.
    ///
    /// **Stability: Provisional.**
    pub fn media_source(mut self, source: RtspMediaSource) -> Self {
        self.media_source = source;
        self
    }

    /// The local ports a session over UDP binds its media sockets in: RTP
    /// on an even port `p` with `lo <= p` and RTCP on `p + 1 <= hi`, tried
    /// from a random even port of the range, wrapping, at most 32 times.
    /// For a firewall that passes media to this host only on known ports
    /// (`udp_port_range(5004, 5019)` gives the ports this client used
    /// before the setting existed). Default: an even pair the operating
    /// system picks.
    ///
    /// [`Self::connect`] refuses a range that holds no such pair (`lo`
    /// above `hi`, `lo` of 0, or no even port with its next one inside).
    /// When no pair of the range is free at SETUP, the default transport
    /// preference sets up over TCP-interleaved instead; `?transport=udp`
    /// fails the SETUP with [`RtspError::Io`]`(AddrInUse)`.
    pub fn udp_port_range(mut self, lo: u16, hi: u16) -> Self {
        self.udp_port_range = Some((lo, hi));
        self
    }

    /// The send buffer (`SO_SNDBUF`) of the control connection: the client's
    /// only TCP connection, which also carries a TCP-interleaved session's
    /// media and a push's frames. Set right after the TCP connect and, for
    /// `rtsps://`, before the TLS handshake. Unset, the default, leaves the
    /// system's buffer alone.
    ///
    /// What a server that stops reading leaves unsent in this machine's
    /// kernel is about the buffer the system GRANTS, never "at most the
    /// request": Linux caps the request at `net.core.wmem_max` and then
    /// doubles it. The cap's default is 4 194 304 on kernels since a 2025
    /// change and 212 992 on older ones: under the old cap a request of
    /// 262 144 holds about 416 KiB and a warning is logged at every
    /// connect; 131072 holds 256 KiB under either. Without the setting
    /// Linux sizes the buffer itself, to a few megabytes (about 2.6 MB,
    /// measured on loopback). A size the system refuses fails the connect with
    /// [`RtspError::Io`]. A UDP session's media sockets are not affected.
    ///
    /// What the kernel holds for a server that stops reading is freed when
    /// the client resets the connection: when its own 5 s write stall ends
    /// it, and, on Linux and Android, when a push the caller cancelled is
    /// closed (see [`RtspPush`](crate::RtspPush)'s "How it ends") and when
    /// [`Self::undelivered_timeout`] has passed after any other end. On macOS
    /// and Windows every end but the write stall leaves it to the system.
    /// This setting bounds the amount. A push's `close()` without a cancel
    /// first sends its queued media and meets the write stall instead.
    ///
    /// [`Self::connect`] refuses 0 and a size above 256 MiB.
    pub fn sndbuf(mut self, bytes: usize) -> Self {
        self.sndbuf = Some(bytes);
        self
    }

    /// How long an ended connection may hold bytes the server has not
    /// acknowledged: 1 s to 60 s, 10 s by default. Counted from the end of
    /// the connection, and a server that takes a few bytes now and then does
    /// not prolong it. When it has passed the client resets the connection,
    /// which discards what the server has not received, and logs one warning
    /// that names the server's address;
    /// [`PushStats::undelivered_bytes`](crate::PushStats::undelivered_bytes)
    /// counts the bytes this machine's kernel had not seen acknowledged then,
    /// and the server may have read some of them. A push over a slow link
    /// needs a longer one than its last bytes take to arrive.
    ///
    /// No call waits for it: a `close()` or a drop returns as it would
    /// without it, and the client's own thread keeps the connection
    /// meanwhile. A process that exits first leaves the bytes to the kernel,
    /// which then keeps them as long as it does for any closed socket. A
    /// child forked while the connection is open or held has a copy of the
    /// socket: until it ends or runs another program, the reset is delayed.
    /// Should the client's thread panic while it follows the connection (a
    /// `tracing` subscriber of the caller's runs on it), the connection is
    /// reset at once, counted like the others but not warned of; a panic
    /// before the end closes the connection in order and leaves its bytes to
    /// the kernel. A connect whose TLS handshake fails or times out is not
    /// covered: that socket closes in order at once, and what the server did
    /// not acknowledge of the handshake stays with the kernel.
    ///
    /// Every ended connection is followed for its first second: an ordinary
    /// end is over within a round trip. One that still holds something then
    /// needs one of 64 places the process has. With a place it is followed
    /// until this time has passed since its end; when all are taken, however
    /// little each holds, it is reset at once, counted and warned of like
    /// the others. The first second has no such number: every connection
    /// followed in it is one the caller itself opened and held a descriptor
    /// for while it lived, so the caller's own rate of ends bounds them.
    ///
    /// Until it is reset an ended connection also takes in what the server
    /// goes on sending, up to its receive buffer.
    ///
    /// Linux and Android only. Elsewhere the value is checked and has no
    /// effect: the connection closes in order and the system keeps what it
    /// holds.
    ///
    /// [`Self::connect`] refuses a value outside the range.
    pub fn undelivered_timeout(mut self, t: Duration) -> Self {
        self.undelivered_timeout = t;
        self
    }

    /// Hands a unit test a clone of the control socket.
    #[cfg(test)]
    pub(crate) fn socket_probe(mut self, tx: std::sync::mpsc::Sender<std::net::TcpStream>) -> Self {
        self.socket_probe = Some(tx);
        self
    }

    /// The client thread's write-stall bound in place of the 5 s one, so a
    /// unit test's own end is what ends the connection.
    #[cfg(test)]
    pub(crate) fn write_stall(mut self, bound: Duration) -> Self {
        self.write_stall = Some(bound);
        self
    }

    /// Override the `User-Agent` header. Default: `tst-rtp/0.1`.
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    /// Connect budget, default 10 s: bounds the TCP connect and, for
    /// `rtsps://`, the TLS handshake together, each socket read and write
    /// of the handshake included. Every address the host resolves to, or
    /// that [`Self::connect_to`] gives, is dialled in turn within the one
    /// budget: each gets what is left of it divided by the addresses left,
    /// so of N addresses that do not answer each takes about 1/N. The walk
    /// ends when a later address's part is under 1 ms. The TLS handshake
    /// runs on the first connection made, and its failure tries no other
    /// address. Name resolution runs before the budget
    /// starts, and so does loading the OS trust store (only for `rtsps://`
    /// without `tls_root_certs`; the first load that yields a certificate
    /// is kept for the process, so later connects skip it).
    /// Expiry is `RtspError::Io(TimedOut)`.
    pub fn connect_timeout(mut self, t: Duration) -> Self {
        self.connect_timeout = t;
        self
    }

    /// Per-read socket timeout of the `rtsps://` TLS handshake: each
    /// socket read of the handshake waits at most this long, or the time
    /// left on the [`Self::connect_timeout`] budget when that is shorter.
    /// Default 100 ms. Must be non-zero: zero fails every connect,
    /// `rtsp://` included, with [`RtspError::Io`].
    ///
    /// Apart from that check it has no effect on a plain `rtsp://`
    /// connect, nor on a connected client: the client's thread reads the
    /// control connection only when it has bytes. How long a request waits is
    /// [`Self::request_timeout`].
    #[deprecated(
        since = "0.11.0",
        note = "bounds only each read of the rtsps:// TLS handshake; connect_timeout bounds the whole handshake; removed in 0.12.0"
    )]
    pub fn read_timeout(mut self, t: Duration) -> Self {
        self.read_timeout = t;
        self
    }

    /// Per-request deadline: how long `options()` / `describe()` /
    /// `setup_*()` / `play()` / `pause()` / `teardown()`
    /// wait for the request to be written and its complete response.
    /// Expiry returns [`RtspError::Timeout`]. `None` disables the deadline
    /// (a silent server parks the call until the cancel handle fires).
    /// Default 10 s, the same as [`Self::connect_timeout`].
    ///
    /// The clock starts when the call hands the request to the client's
    /// thread, so it covers the write too: a request the peer has not
    /// taken in full by the deadline is a `Timeout`, and its unwritten
    /// bytes stay queued and may still go out. A response that completes
    /// after the deadline is a `Timeout`, not a late success. Once the
    /// request is written, a cancel is seen within ~100 ms, with or
    /// without a deadline.
    ///
    /// Separately, queued bytes the peer takes none of for 5 s end the
    /// control connection: a request still waiting then fails with
    /// [`RtspError::Io`]`(TimedOut)`, and so does every later request.
    ///
    /// Replies are matched to requests by `CSeq`: a reply carrying the
    /// `CSeq` of a request that already timed out is dropped, so the next
    /// request is not answered with it.
    ///
    /// A duration too large to form an `Instant` deadline (e.g.
    /// [`Duration::MAX`]) behaves as `None` (no deadline) rather than
    /// panicking.
    pub fn request_timeout(mut self, t: Option<Duration>) -> Self {
        self.request_timeout = t;
        self
    }

    /// Override the rustls root certificate store for `rtsps://`
    /// connections. Default: the operating system's trust store.
    #[cfg(feature = "tls")]
    pub fn tls_root_certs(mut self, certs: rustls::RootCertStore) -> Self {
        self.tls_root_certs = Some(certs);
        self
    }

    /// Dial these addresses, and only these, in place of resolving the
    /// URL's host.
    ///
    /// For a service that dials addresses its users name: it resolves the
    /// host, checks every address, and gives the checked ones here, so the
    /// address checked is the address dialled. They are dialled in this
    /// order at the URL's port (or the scheme's default), each in canonical
    /// form (an IPv4-mapped IPv6 address goes out over IPv4), and share the
    /// one [`Self::connect_timeout`] budget. When all of them fail the last
    /// connect error is returned; the host is never resolved.
    ///
    /// The URL's host stays the name: in the request URI and, for
    /// `rtsps://`, as the TLS server name and the name the certificate is
    /// checked against. A URL whose host is itself an IP literal may be
    /// given other addresses: they are dialled, and the certificate is
    /// checked against the URL's literal.
    ///
    /// A client given addresses also goes nowhere a server's reply names. A
    /// host name in a SETUP reply's `source=` is not resolved (the media is
    /// taken from the address dialled), and a SETUP reply that moves the
    /// media to a multicast group fails with
    /// [`RtspError::UnsupportedTransport`], its session torn down. A
    /// redirect is never followed, with or without this setting: a service
    /// that follows one resolves, checks and gives the new host's addresses
    /// itself.
    ///
    /// [`Self::connect`] refuses an empty list, and an address that is
    /// unspecified, multicast or broadcast. Default: the host is resolved.
    /// A URL cannot set it.
    ///
    /// **Stability: Provisional.**
    pub fn connect_to(mut self, addrs: &[IpAddr]) -> Self {
        self.connect_to = Some(addrs.to_vec());
        self
    }

    /// Where [`Self::connect_to`] dials, checked; `None` when the URL's
    /// host is to be resolved.
    fn dial_addrs(&self) -> Result<Option<Vec<SocketAddr>>, RtspError> {
        self.connect_to
            .as_deref()
            .map(|addrs| checked_dial_addrs(addrs, self.url.port))
            .transpose()
            .map_err(|_| RtspError::Io(std::io::ErrorKind::InvalidInput))
    }

    /// Connect, returning the live client.
    ///
    /// Unless [`Self::no_auto_keepalive`] was set, the keepalive
    /// pings (`GET_PARAMETER` where the server lists it, else `OPTIONS`)
    /// are started here, on the client's thread, with the
    /// [`Self::keepalive_interval`] override when one was supplied
    /// (otherwise the cadence derives from the session timeout — the
    /// 60 s default now, retuned when SETUP learns the
    /// server-advertised value).
    ///
    /// # Errors
    ///
    /// - [`RtspError::InvalidHeader`], before any socket is opened, for a
    ///   User-Agent or credential holding a control byte.
    /// - [`RtspError::Io`]`(InvalidInput)`, before any socket is opened,
    ///   for a [`Self::udp_port_range`] that holds no pair, and for a
    ///   [`RtspMediaSource::Ip`] no datagram can come from (an unspecified,
    ///   multicast or broadcast address), for a [`Self::sndbuf`] of 0 or
    ///   above 256 MiB, for a [`Self::connect_to`] list that is empty or
    ///   holds an address that names no single host, and for a
    ///   [`Self::undelivered_timeout`] outside 1 s to 60 s.
    /// - The errors of [`RtspClient::connect_with`].
    pub fn connect(self) -> Result<RtspClient, RtspError> {
        // Fail fast on header injection: a User-Agent or credential
        // (username/password) carrying CR/LF/NUL/control bytes would be
        // serialized verbatim into the User-Agent / Authorization header and
        // smuggle a second header or whole request onto the wire.
        // Reject before opening the socket so a malicious value never reaches
        // the network. The encode path also re-validates as a backstop, but
        // catching it here gives a clean error and never touches the wire.
        validate_header_field(&self.user_agent, "User-Agent contains a control byte")?;
        if let Some(user) = &self.username {
            validate_header_field(user, "auth username contains a control byte")?;
        }
        if let Some(pass) = &self.password {
            validate_header_field(
                pass.expose_secret(),
                "auth password contains a control byte",
            )?;
        }
        if let Some((lo, hi)) = self.udp_port_range
            && even_rtp_ports(lo, hi).is_none()
        {
            return Err(RtspError::Io(std::io::ErrorKind::InvalidInput));
        }
        if let Some(n) = self.sndbuf
            && !(1..=tst_core::url::common::MAX_BYTE_SIZE).contains(&n)
        {
            return Err(RtspError::Io(std::io::ErrorKind::InvalidInput));
        }
        if !(Duration::from_secs(1)..=Duration::from_secs(60)).contains(&self.undelivered_timeout) {
            return Err(RtspError::Io(std::io::ErrorKind::InvalidInput));
        }
        if !self.media_source.is_usable() {
            return Err(RtspError::Io(std::io::ErrorKind::InvalidInput));
        }
        let connect_to = self.dial_addrs()?;

        // Bake builder-supplied credentials into the URL so the connect
        // path hands them to the client's engine from
        // `url.username/password`. The URL
        // already carries credentials when the caller passed
        // `rtsp://user:pass@host/...`; explicit builder `.auth()` calls
        // override.
        let mut url = self.url.clone();
        if self.username.is_some() {
            url.username = self.username.clone();
        }
        if self.password.is_some() {
            url.password = self.password.clone();
        }
        let params = ConnectParams {
            connect_timeout: self.connect_timeout,
            read_timeout: self.read_timeout,
            request_timeout: self.request_timeout,
            user_agent: self.user_agent,
            auth_schemes: self.auth_schemes,
            media_source: self.media_source,
            udp_port_range: self.udp_port_range,
            sndbuf: self.sndbuf,
            connect_to,
            undelivered_timeout: self.undelivered_timeout,
            #[cfg(test)]
            socket_probe: self.socket_probe,
            #[cfg(test)]
            exit_gate: None,
            #[cfg(test)]
            drop_gate: self.drop_gate,
            #[cfg(test)]
            write_stall: self.write_stall,
            #[cfg(test)]
            done_gate: self.done_gate,
            #[cfg(test)]
            tail_places: self.tail_places,
        };
        #[cfg(feature = "tls")]
        let mut client =
            RtspClient::connect_with_params(&url, self.tls_root_certs.clone(), params)?;
        #[cfg(not(feature = "tls"))]
        let mut client = RtspClient::connect_with_params(&url, None, params)?;
        if !self.no_auto_keepalive {
            client.spawn_keepalive_if_needed(self.keepalive_interval_override)?;
        }
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every URL field survives the parsed-URL constructor.
    #[test]
    fn from_url_keeps_every_url_field() {
        let url = RtspUrl::parse(
            "rtsp://u:p@h:1/x?transport=tcp&rtsp_version=2.0&tcp_keepalive=7&recv_timeout=250",
        )
        .unwrap();
        let b = RtspClientBuilder::from_url(url);
        assert_eq!(b.url.transport_preference, RtspTransportPref::ForceTcp);
        assert_eq!(b.url.rtsp_version, RtspVersion::V2_0);
        assert_eq!(b.url.tcp_keepalive, Some(Duration::from_secs(7)));
        assert_eq!(b.url.recv_timeout, Some(Duration::from_millis(250)));
        assert_eq!(b.username.as_deref(), Some("u"));
        assert_eq!(
            b.password
                .as_ref()
                .map(|p| p.expose_secret().to_owned())
                .as_deref(),
            Some("p")
        );
    }

    /// Both knob homes land on the same `RtspUrl` field: the builder
    /// setter and the `?tcp_keepalive=` URL query (already baked in by
    /// `new`), so `connect` needs no separate plumbing for either.
    #[test]
    fn tcp_keepalive_builder_and_url_paths_set_knob() {
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:8554/live")
            .unwrap()
            .tcp_keepalive(Duration::from_secs(15));
        assert_eq!(b.url.tcp_keepalive, Some(Duration::from_secs(15)));

        let b = RtspClientBuilder::new("rtsp://127.0.0.1:8554/live?tcp_keepalive=9").unwrap();
        assert_eq!(b.url.tcp_keepalive, Some(Duration::from_secs(9)));
    }

    // --- User-Agent / credential header injection rejected at connect,
    // before the socket opens. ---

    #[test]
    fn connect_rejects_crlf_user_agent_before_socket() {
        // A CRLF in the User-Agent would inject an Authorization header onto
        // the wire. `connect` must reject it with InvalidHeader *before*
        // touching the network — so this fails fast even though the host is
        // unroutable. (If validation were skipped we'd instead get an Io/
        // timeout error from the connect attempt.)
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:9/live")
            .unwrap()
            .user_agent("evil\r\nAuthorization: Basic injected");
        let e = b.connect().unwrap_err();
        assert!(
            matches!(e, RtspError::InvalidHeader { .. }),
            "expected InvalidHeader, got {e:?}"
        );
    }

    #[test]
    fn connect_rejects_nul_user_agent() {
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:9/live")
            .unwrap()
            .user_agent("evil\0nul");
        assert!(matches!(
            b.connect().unwrap_err(),
            RtspError::InvalidHeader { .. }
        ));
    }

    #[test]
    fn connect_rejects_crlf_in_credentials() {
        // Credentials flow into the Authorization header; a CRLF in the
        // username is the same injection.
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:9/live")
            .unwrap()
            .auth("user\r\nX-Evil: 1", SecretString::new("pw".into()));
        assert!(matches!(
            b.connect().unwrap_err(),
            RtspError::InvalidHeader { .. }
        ));

        let b = RtspClientBuilder::new("rtsp://127.0.0.1:9/live")
            .unwrap()
            .auth("user", SecretString::new("pw\r\nX-Evil: 1".into()));
        assert!(matches!(
            b.connect().unwrap_err(),
            RtspError::InvalidHeader { .. }
        ));
    }

    #[test]
    fn transport_preference_overrides_url_query() {
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:8554/s?transport=udp")
            .unwrap()
            .transport_preference(RtspTransportPref::ForceTcp);
        assert_eq!(b.url.transport_preference, RtspTransportPref::ForceTcp);
    }

    /// The version setter overrides the URL's `?rtsp_version=` query.
    #[test]
    fn rtsp_version_setter_overrides_the_url_query() {
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:8554/x?rtsp_version=1.0")
            .unwrap()
            .rtsp_version(RtspVersion::V2_0);
        assert_eq!(b.url.rtsp_version, RtspVersion::V2_0);
    }

    /// A range with no even RTP port whose next port is inside it is
    /// refused at connect, before any socket: the host is unroutable, so a
    /// connect attempt would be another error.
    #[test]
    fn a_port_range_that_holds_no_pair_is_refused() {
        for (lo, hi) in [(5005, 5006), (0, 10), (6000, 5000), (65535, 65535)] {
            let r = RtspClientBuilder::new("rtsp://127.0.0.1:9/live")
                .unwrap()
                .udp_port_range(lo, hi)
                .connect();
            assert!(
                matches!(r, Err(RtspError::Io(std::io::ErrorKind::InvalidInput))),
                "{lo}-{hi}: {:?}",
                r.err()
            );
        }
    }

    /// An `Ip` media source no datagram can come from (unspecified,
    /// multicast, broadcast, also IPv4-mapped) is refused at connect,
    /// before any socket, as a port range without a pair is; one that can
    /// passes that check (the connect to the closed port fails otherwise).
    #[test]
    fn an_ip_media_source_no_datagram_can_come_from_is_refused() {
        let connect = |ip: &str| {
            RtspClientBuilder::new("rtsp://127.0.0.1:9/live")
                .unwrap()
                .media_source(RtspMediaSource::Ip(ip.parse().unwrap()))
                .connect()
        };
        for ip in [
            "0.0.0.0",
            "::",
            "239.1.1.1",
            "ff15::1",
            "255.255.255.255",
            "::ffff:255.255.255.255",
            "::ffff:0.0.0.0",
        ] {
            let r = connect(ip);
            assert!(
                matches!(r, Err(RtspError::Io(std::io::ErrorKind::InvalidInput))),
                "{ip}: {:?}",
                r.err()
            );
        }
        for ip in ["127.0.0.2", "::1", "10.0.0.5"] {
            let r = connect(ip);
            assert!(
                !matches!(r, Err(RtspError::Io(std::io::ErrorKind::InvalidInput))),
                "{ip}: {:?}",
                r.err()
            );
        }
    }

    #[test]
    fn rtsp_client_builder_request_timeout_defaults_to_ten_seconds() {
        let b = RtspClientBuilder::new("rtsp://127.0.0.1:1/x").unwrap();
        assert_eq!(b.request_timeout, Some(Duration::from_secs(10)));
        assert_eq!(
            ConnectParams::default().request_timeout,
            Some(Duration::from_secs(10)),
            "the bare connect() entry points must carry the same default"
        );
        let b = b.request_timeout(None);
        assert_eq!(b.request_timeout, None);
    }
}
