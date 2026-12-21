//! [`HttpLimits`]: the bounds the built-in HTTP server holds every client to.

use std::time::Duration;

/// The bounds the built-in HTTP server holds every client to.
///
/// Set them with [`HlsPublisherBuilder::http_limits`], the `with_*`
/// setters below, or the `hls://` URL keys of the same names
/// (`request_timeout` and `write_timeout` in milliseconds). With
/// [`HlsConfig::serve`] set, [`HlsConfig::validate`] refuses a zero in any
/// field but `min_send_rate` and `send_buffer`, a `max_header_bytes`,
/// `max_headers` or `send_buffer` over its most, and a `max_connections`
/// the platform's `usize` cannot hold; without a server they are ignored.
///
/// A connection holds one of the `max_connections` places from its accept to
/// its end, or until a newcomer at the cap takes its place (see
/// `max_connections`). When the server ends a connection (after a
/// `Connection: close` or HTTP/1.0 response, at the head deadline, after a
/// 431, or once the client has ended its side), the connection keeps its
/// place while the kernel still holds bytes the client has not taken: the
/// server shuts its side, reads on and discards what the client still sends,
/// and frees the place once the client has taken every byte, or resets the
/// connection when the client takes nothing for `write_timeout` or less than
/// `min_send_rate` over one, sends more than 64 KiB, the network reports the
/// connection gone, or the server stops. A slow client still reading gets
/// every byte, and the kernel never holds unsent bytes for more connections
/// than the cap. The server reads that count only on Linux and macOS:
/// elsewhere the client's end of its side ends the wait with a close, so a
/// client that ends its side and reads nothing leaves its bytes in the
/// kernel, and a client still reading one `write_timeout` after the server's
/// end is reset. There a client that takes the whole response but keeps its
/// socket open also holds its place until `write_timeout`, and is then reset
/// and counted in `write_timeouts`.
///
/// [`HlsPublisherBuilder::http_limits`]: crate::HlsPublisherBuilder::http_limits
/// [`HlsConfig::serve`]: crate::HlsConfig::serve
/// [`HlsConfig::validate`]: crate::HlsConfig::validate
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpLimits {
    /// Connections served at once, one the server has ended and that still
    /// holds its place included (default 256). At the cap a newcomer takes
    /// the place of an idle connection: one waiting for its first request
    /// or for the next with nothing of it in progress (no response being
    /// sent or left to write, no bytes from its client waiting unread in
    /// the kernel, none its client has not acknowledged). Of the idle
    /// connections it takes the oldest of the client source that holds the
    /// most places; a source is an IPv4 address or an IPv6 /64, and an
    /// IPv4-mapped address counts as its IPv4 address. That connection is
    /// closed. Failing an idle one, the newcomer takes the place of a
    /// stalled connection: its client has taken nothing for 3 s, or half of
    /// `write_timeout` when that is shorter, while the server has bytes for
    /// it. It is taken only from the source that holds the most places, the
    /// one stalled longest, and it is reset, cutting what it was sent.
    /// Either is counted in `connections_evicted`. With neither, the
    /// newcomer is closed at once, with nothing sent. There is no number of
    /// places per source to set.
    ///
    /// On Linux and macOS a client has taken what it has acknowledged.
    /// Elsewhere it has taken what the kernel took from the server, so a
    /// connection is stalled only while a write waits (never once the
    /// server has ended it), and only a connection never written to is
    /// idle, or one whose request waits unread; the kernel takes bytes in
    /// steps, which for a client that reads slowly can come further apart
    /// than the bound (on Linux, where this reading is not used: 6.5 to
    /// 7.7 s behind a 285 kbit/s link), so there such a client can lose its
    /// place, which was not measured. On Linux and macOS a client that
    /// takes bytes, however slowly, is not stalled: measured between Linux
    /// hosts 20 ms apart, an application that reads 32 KiB a second
    /// (`min_send_rate`'s default) left at most 1.9 s between two
    /// acknowledgments, one that reads 16 KiB a second 2.8 s, and a client
    /// behind a 285 kbit/s link 0.15 s. Below a `write_timeout` of 6 s, a client whose
    /// acknowledgments come further apart than half of it can lose its
    /// place; at such a timeout, a client that reads 32 KiB a second is
    /// reset by `write_timeout` itself (measured: 5.6 to 7.0 s between two
    /// writes the kernel took). A client that pauses longer than the bound
    /// while every place is held loses its connection to the next newcomer
    /// (measured: reset 3.1 s into a pause; requested again from the start,
    /// the segment came whole).
    ///
    /// Measured on loopback, 100 requests of an honest client in each run.
    /// Against as many clients as the cap that request a segment, read
    /// nothing and connect again after each reset: at a cap of 8 with
    /// `write_timeout` 2 s, 67 to 68 served from the same address or
    /// another (1 to 5 before this rule), 21 to 28 `hlss://` requests from
    /// the same address; with the default `write_timeout`, 24 served in
    /// 10 s (none before) and 9 `hlss://` requests from another address.
    /// Against clients that connect, send nothing and connect again as soon
    /// as they are closed (8 at a cap of 8, 256 at a cap of 64): a client
    /// of another address was served 100 of 100 times whether it waited 1,
    /// 10 or 50 ms after its connect (1, 0 and 0 before, at a cap of 8), and
    /// so were 100 of 100 `hlss://` clients of another address (18 and 1
    /// before). A client of the same address that has not yet sent its
    /// request is closed in its turn: every `hlss://` client during its TLS
    /// handshake, and a plain client that waits a millisecond or more after
    /// its connect (at a cap of 64 against 256, in runs before and after
    /// this rule: 0 to 2 of 100 `hlss://` clients served, 36 to 100 of 100
    /// plain clients that waited 1 ms, 1 of 100 that waited 10 ms, and 300
    /// of 300 that sent their request with their connect).
    ///
    /// Still not bounded: one client more than the cap that connects again
    /// at once takes each place as it becomes stalled, before most
    /// newcomers (9 at a cap of 8: 1 to 2 of 100 served, from the same
    /// address or another); holding every place so takes about
    /// `max_connections` new connections in each stall bound (about 85 a
    /// second at the defaults, against about nine before). A client that
    /// takes a few bytes within every bound is not stalled and holds its
    /// place until `min_send_rate` judges it (clients that read 1.5 to 2 KB
    /// every 0.5 to 2 s over a 1 500-byte link: 8 to 11 of 100 served). An `hlss://` client is idle
    /// during its handshake, so clients that read nothing and connect again
    /// after each reset take its place, from any address. Keep the default
    /// loopback bind, or put a reverse proxy in front of the server, when
    /// clients are not trusted.
    pub max_connections: u64,
    /// How long the TLS handshake may take, and then each request head,
    /// each on its own (default 10 s). It also ends a keep-alive connection
    /// that sends no next request within it, counted from when the last
    /// response is in the kernel, not from when the client has it.
    pub request_timeout: Duration,
    /// How long a write may make no progress before the connection is
    /// reset (default 30 s); once the server has ended the connection, how
    /// long the client may take none of the bytes the kernel still holds.
    pub write_timeout: Duration,
    /// The slowest a client may take a response, in bytes a second
    /// (default 32 KiB, 262 kbit/s of payload: a link must carry about
    /// 275 kbit/s (measured)); 0 turns the rule off. While the
    /// server sends a response's body, over each `write_timeout` the kernel
    /// must take at least this from it; the time between requests counts
    /// for nothing, and the bytes that fill the kernel's buffer at a
    /// response's start do not count. Only a response that outlasts the
    /// kernel's buffer and hyper's by a `write_timeout` is judged: hyper
    /// lets go of a body once the rest of it fits in its write buffer (up
    /// to seven 64 KiB chunks, about 450 KB), and the kernel holds about
    /// 420 KB more at the default `send_buffer` on Linux, so a response
    /// under about 0.9 MB is never judged, nor the last 0.9 MB of a larger
    /// one. Where
    /// the kernel's count of the bytes it holds is read (Linux, macOS), a
    /// connection the server has ended is held to it too: over each
    /// `write_timeout` of its linger the client must take that much of what
    /// is left. A client that takes less is reset and counted in
    /// `write_timeouts`, at most one more `write_timeout` after the window
    /// ends.
    pub min_send_rate: u64,
    /// The largest request head, start line included, in bytes (default
    /// 16 KiB, at most 64 KiB). A larger one is answered 431 and the
    /// connection closed.
    pub max_header_bytes: u64,
    /// The most header lines in one request (default 64, at most 1 024).
    /// More are answered 431 and the connection closed.
    pub max_headers: u64,
    /// Each connection's send buffer in the kernel, in bytes (default
    /// 256 KiB, at most 256 MiB); 0 leaves it to the kernel's own
    /// sizing, which grows a loopback connection's buffer to about 2.6 MB
    /// on Linux and a distant one's up to the system's most. It bounds what
    /// the kernel holds for a client that stops reading, which the cap
    /// multiplies. Linux doubles the value set for its own bookkeeping and
    /// holds about 416 KiB at the default, which carries about 40 Mbit/s to
    /// a client 100 ms away (measured on Linux: 37 to 42 Mbit/s); where it
    /// is not doubled, about 21 Mbit/s by arithmetic (256 KiB a round trip;
    /// not measured).
    pub send_buffer: u64,
}

/// The most `max_header_bytes` may be. Below it every head too large is
/// answered 431; above it hyper would answer a request target over 65 534
/// bytes 414 instead.
pub(crate) const MAX_HEADER_BYTES: u64 = 64 * 1024;

/// The most `max_headers` may be. hyper parses up to 100 header lines into
/// arrays on the stack; above that it allocates two arrays of `max_headers`
/// 32-byte slots for every parse of a head, and parses again each time more
/// of a head arrives: 64 KiB a parse at this bound, which is ten times
/// hyper's own default.
pub(crate) const MAX_HEADERS: u64 = 1024;

/// The most `send_buffer` may be: the most a byte size in a URL may be
/// (`tst_core`'s `MAX_BYTE_SIZE`), far above what a kernel grants (Linux
/// caps it at `wmem_max`).
pub(crate) const MAX_SEND_BUFFER: u64 = 256 * 1024 * 1024;

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_connections: 256,
            request_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(30),
            min_send_rate: 32 * 1024,
            max_header_bytes: 16 * 1024,
            max_headers: 64,
            send_buffer: 256 * 1024,
        }
    }
}

impl HttpLimits {
    /// Sets `max_connections`; see the field's documentation.
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: u64) -> Self {
        self.max_connections = max_connections;
        self
    }

    /// Sets `request_timeout`; see the field's documentation.
    #[must_use]
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    /// Sets `write_timeout`; see the field's documentation.
    #[must_use]
    pub fn with_write_timeout(mut self, write_timeout: Duration) -> Self {
        self.write_timeout = write_timeout;
        self
    }

    /// Sets `min_send_rate`; see the field's documentation.
    #[must_use]
    pub fn with_min_send_rate(mut self, min_send_rate: u64) -> Self {
        self.min_send_rate = min_send_rate;
        self
    }

    /// Sets `max_header_bytes`; see the field's documentation.
    #[must_use]
    pub fn with_max_header_bytes(mut self, max_header_bytes: u64) -> Self {
        self.max_header_bytes = max_header_bytes;
        self
    }

    /// Sets `max_headers`; see the field's documentation.
    #[must_use]
    pub fn with_max_headers(mut self, max_headers: u64) -> Self {
        self.max_headers = max_headers;
        self
    }

    /// Sets `send_buffer`; see the field's documentation.
    #[must_use]
    pub fn with_send_buffer(mut self, send_buffer: u64) -> Self {
        self.send_buffer = send_buffer;
        self
    }

    /// The first field that is zero where zero is not allowed, or over its
    /// most, named.
    pub(crate) fn validate(&self) -> Option<String> {
        self.validate_on(u64::try_from(usize::MAX).unwrap_or(u64::MAX))
    }

    /// [`validate`](Self::validate) on a platform whose `usize` holds at
    /// most `usize_max`: `max_connections` sizes the server's semaphore.
    fn validate_on(&self, usize_max: u64) -> Option<String> {
        let zero = [
            ("max_connections", self.max_connections == 0),
            ("request_timeout", self.request_timeout.is_zero()),
            ("write_timeout", self.write_timeout.is_zero()),
            ("max_header_bytes", self.max_header_bytes == 0),
            ("max_headers", self.max_headers == 0),
        ];
        if let Some((name, _)) = zero.iter().find(|(_, z)| *z) {
            return Some(format!("http_limits.{name} must be > 0"));
        }
        let most = [
            ("max_connections", self.max_connections, usize_max),
            ("max_header_bytes", self.max_header_bytes, MAX_HEADER_BYTES),
            ("max_headers", self.max_headers, MAX_HEADERS),
            ("send_buffer", self.send_buffer, MAX_SEND_BUFFER),
        ];
        most.iter()
            .find(|(_, value, most)| value > most)
            .map(|(name, _, most)| format!("http_limits.{name} must be at most {most}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_bound_over_its_most_is_refused() {
        let ok = HttpLimits::default()
            .with_max_header_bytes(MAX_HEADER_BYTES)
            .with_max_headers(MAX_HEADERS);
        assert_eq!(ok.validate(), None);
        let bytes = ok.with_max_header_bytes(MAX_HEADER_BYTES + 1).validate();
        assert_eq!(
            bytes.as_deref(),
            Some("http_limits.max_header_bytes must be at most 65536")
        );
        let lines = ok.with_max_headers(MAX_HEADERS + 1).validate();
        assert_eq!(
            lines.as_deref(),
            Some("http_limits.max_headers must be at most 1024")
        );
    }

    #[test]
    fn a_cap_the_platforms_usize_cannot_hold_is_refused() {
        // A 32-bit platform's `usize`, reachable here on any platform.
        let usize_max = u64::from(u32::MAX);
        let ok = HttpLimits::default().with_max_connections(usize_max);
        assert_eq!(ok.validate_on(usize_max), None);
        let over = ok
            .with_max_connections(usize_max + 1)
            .validate_on(usize_max);
        assert_eq!(
            over.as_deref(),
            Some("http_limits.max_connections must be at most 4294967295")
        );
        assert_eq!(
            HttpLimits::default()
                .with_max_connections(u64::MAX)
                .validate_on(u64::MAX),
            None
        );
    }

    #[test]
    fn a_send_buffer_of_zero_is_allowed_and_one_over_its_most_refused() {
        let ok = HttpLimits::default().with_send_buffer(0);
        assert_eq!(ok.validate(), None);
        assert_eq!(ok.with_send_buffer(MAX_SEND_BUFFER).validate(), None);
        let over = ok.with_send_buffer(MAX_SEND_BUFFER + 1).validate();
        assert_eq!(
            over.as_deref(),
            Some("http_limits.send_buffer must be at most 268435456")
        );
    }
}
