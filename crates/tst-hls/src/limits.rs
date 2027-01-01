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
/// the platform's `usize` cannot hold; without a server (that field
/// `false`, or a build without the `serve` feature) they are ignored.
///
/// A connection holds one of the `max_connections` places from its accept to
/// its end, or until a newcomer at the cap takes its place (see
/// `max_connections`). When the server ends a connection (after a
/// `Connection: close` or HTTP/1.0 response, at the head deadline, after a
/// 431, or once the client has ended its side), the connection keeps its
/// place while the kernel still holds bytes the client has not taken: the
/// server shuts its side, reads on and discards what the client still sends,
/// and closes the connection, which frees the place, once the client has
/// taken every byte. That close comes at once when the client has ended its
/// side; otherwise the server reads on for up to 250 ms more, since a close
/// with bytes from the client unread is a reset. A newcomer at the cap takes
/// such a place, and the connection is closed at once: on Linux and macOS as
/// soon as the client has taken every byte, on Windows once the server's look
/// at its count, every 50 ms, has found that (a newcomer before it is
/// refused). Before the close the server reads what has arrived, without a
/// wait: only a client whose bytes arrive after that last read can be reset by
/// the close. The server resets the connection when the client takes nothing
/// for `write_timeout` or less than `min_send_rate` over one, sends more than
/// 64 KiB, the network reports the connection gone, or the server stops, or,
/// at the cap on Linux and macOS, once the client has taken nothing for 3 s
/// (half of `write_timeout` when shorter) and a newcomer of another source
/// takes its place (see `max_connections`). A client still reading gets every
/// byte unless one of these ends it. On Linux and macOS a connection gives its
/// place back only when the kernel holds no unsent bytes for it, or with a
/// reset, which discards them. On Windows that rests on the system's TCP
/// statistics, which have not been verified on a path that loses packets. On
/// Windows a connection whose client has taken every byte, while it is still
/// read on, has the server's side shut, and is then closed, not reset, also
/// when its client sends more than 64 KiB or the server stops: neither waits
/// for a last read, and what the system then does with bytes of the client's
/// that were left unread was not run there. The server counts the bytes its
/// kernel holds on Linux, macOS and Windows 10, version 1703 or later. Where
/// it cannot, the client's
/// end of its side ends the wait with a close, so a client that ends its side
/// and reads nothing leaves its bytes in the kernel, and a client still
/// reading one `write_timeout` after the server's end is reset (on Windows
/// closed in order, its side being shut). There a client that takes the whole
/// response but keeps its socket open also holds its place until
/// `write_timeout`, and is then counted in `write_timeouts`.
///
/// Each connection's receive buffer in the kernel is set to 64 KiB, which no
/// field here changes: a request head is at most that large, and the server
/// takes no request body. That is the size set, not the most the kernel
/// holds: Linux doubles it (131 072 bytes read back), and another system may
/// hold more too.
///
/// [`HlsPublisherBuilder::http_limits`]: crate::HlsPublisherBuilder::http_limits
/// [`HlsConfig::serve`]: crate::HlsConfig::serve
/// [`HlsConfig::validate`]: crate::HlsConfig::validate
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpLimits {
    /// Connections served at once, one the server has ended and that still
    /// holds its place included (default 256). At the cap a newcomer takes the
    /// place of an idle connection: one waiting for its first request or for
    /// the next with nothing of it in progress (no response being sent or left
    /// to write, no bytes from its client waiting unread in the kernel, none
    /// its client has not acknowledged). Of the client sources with an idle
    /// connection, the one that holds the most places gives its oldest idle
    /// connection, which is closed; a source is an IPv4 address or an IPv6 /64,
    /// and an IPv4-mapped address counts as its IPv4 address. Failing an idle
    /// one, the newcomer takes the place of a stalled connection: one whose
    /// client has taken nothing for 3 s (or for half of `write_timeout`, when
    /// that is shorter) while the server has bytes for it; part of that time
    /// may have passed with a place free. Of the sources with a stalled
    /// connection, the newcomer's own left out, the one that holds the most
    /// places gives its connection stalled longest, which is reset, cutting
    /// what it was sent. Either is counted in `connections_evicted`. With
    /// neither, the newcomer is closed at once, with nothing sent. There is no
    /// number of places per source to set.
    ///
    /// After a newcomer has taken a place, the server gives the connection
    /// whose place was taken a turn to close before it accepts the next one,
    /// so it holds `max_connections` sockets and a few open (measured on Linux
    /// against clients that send nothing, at caps of 64 and 256). A newcomer
    /// that finds several ended connections whose clients have taken every
    /// byte takes the place of one, the oldest, and the others keep theirs
    /// (measured on Linux, on loopback, by the server's own count of its open
    /// sockets, in a test build that marked every connection at the cap as
    /// such a one and then connected as many newcomers: 1 over the cap at caps
    /// of 100 to 1 600; where the newcomers came right behind those
    /// connections, up to 2 over the cap at 256 and 400, up to 5 at 800 and
    /// up to 14 at 1 600, in ten runs each).
    /// Clients that connect faster than the server takes them wait,
    /// unaccepted, in the listen queue. A connection that waits there is
    /// not the server's yet: no limit here applies to it, no statistic counts
    /// it, and its receive buffer is set to 64 KiB only when it is accepted.
    /// The server asks for a queue of 4 096 connections; the system may cut
    /// that (Linux to
    /// `net.core.somaxconn`; macOS to `kern.ipc.somaxconn`, 128 unless it
    /// was raised; a Windows Server 2025 machine held 200 when measured).
    /// Until the accept the system's own receive size applies, so the queue
    /// can hold memory in the kernel: on Linux 7.0, at its default of 131 072
    /// bytes, a waiting connection whose client had sent all it could held
    /// about 114 KiB of it (measured with 50, on loopback), which for 4 096
    /// of them comes to about 460 MiB (by multiplication, not a bound). When
    /// the server stops, the connections still in the queue end without an
    /// answer, and no statistic counts them.
    /// Each newcomer waits its turn behind those ahead of it, and one that
    /// comes to a full queue is not taken: its client repeats the connect a
    /// second or more later, or gives up (measured on Linux, on loopback,
    /// against 2 048 clients that connect, send nothing and connect again as
    /// soon as they are closed, at a cap of 64: 1 984 of them waited and a
    /// client that sent its request with its connect was answered within
    /// 84 ms; with a queue of 1 024, in nine runs 27 of its 900 connects took
    /// a second or more, and in a tenth a connect failed).
    ///
    /// A newcomer never takes a stalled place of its own source, so clients
    /// that read nothing and connect again cannot take each other's places
    /// before others can. The cost falls on clients behind the same address as
    /// such clients: behind one NAT or reverse proxy, or on a loopback-only
    /// bind, a stalled connection is displaced by no newcomer and holds its
    /// place until `write_timeout` (measured: an honest client from the address
    /// of eight or nine clients that read nothing and connect again, at a cap
    /// of 8 and `write_timeout` 2 s, was served 0 to 5 times of 100, one from
    /// another address 67 to 68).
    ///
    /// On Linux and macOS a client has taken what it has acknowledged.
    /// Elsewhere it has taken what the kernel took from the server, so a
    /// connection is stalled only while a write waits (never once the server
    /// has ended it), and only a connection never written to is idle, or one
    /// whose request waits unread: a keep-alive connection between two requests
    /// keeps its place until `request_timeout`. The kernel takes bytes in
    /// steps, which for a client that reads slowly can come further apart than
    /// the bound (on Linux, where this reading is not used: 6.5 to 7.7 s behind
    /// a 285 kbit/s link), so there such a client can lose its place, which was
    /// not measured.
    ///
    /// A client's kernel acknowledges in steps too, and how far apart they come
    /// depends on the round trip. Measured between two Linux network namespaces
    /// with a 1 500-byte MTU, the longest gap between two acknowledgments of an
    /// application that reads 32 KiB a second (`min_send_rate`'s default) was
    /// 4.0 s at a round trip of about 0 ms, 10.8 s at 2 ms, 3.9 s at 10 ms and
    /// 1.9 s at 40 ms, and of one that reads 80 KiB every 2 s 7.9, 8.0, 3.9 and
    /// 2.0 s; behind a 285 kbit/s link 0.15 s. So while every place is held, a
    /// client that reads below about 1 Mbit/s over a path under about 10 ms,
    /// such as a LAN, can be taken for a stalled one and reset for a newcomer
    /// from another source (measured with four readers of 32 or 64 KiB a
    /// second, or of 80 KiB every 2 s, at a cap of 4 and a newcomer of another
    /// source every 100 ms for 70 to 84 s: reset for newcomers 2 to 14 times at
    /// a round trip of about 0 ms, up to 4 times at 2 ms, up to 5 at 10 ms,
    /// never at 40 ms); a cap that the expected viewers never fill keeps the
    /// rule from acting. Under a `write_timeout` below 6 s, a client whose
    /// acknowledgments come further apart than half of it can lose its place;
    /// at such a timeout, a client that reads 32 KiB a second is reset by
    /// `write_timeout` itself (measured: 5.6 to 7.0 s between two writes the
    /// kernel took). A client that pauses longer than the bound while every
    /// place is held can lose its connection to a newcomer from another
    /// source; the places of ended connections whose clients have taken every
    /// byte (on Windows once the server's look at its count has found that),
    /// and of idle ones, go first (measured: reset 3.1 s into a pause;
    /// requested again from the start, the segment came whole).
    ///
    /// Measured on loopback, 100 requests of an honest client from another
    /// address in each run, at a cap of 8 unless named. Against as many clients
    /// as the cap, or one more, that request a segment, read nothing and
    /// connect again after each reset: with `write_timeout` 2 s, 67 to 68
    /// served (1 to 5 before this rule) and 42 to 59 `hlss://` requests; with
    /// the default `write_timeout`, 24 served in 10 s (none before) and 16 to
    /// 22 `hlss://` requests; 257 such clients at the default cap of 256: 98 to
    /// 99 served. Against 9 readers of one address taking their segments and 7
    /// clients of another that read nothing, at a cap of 16: 21 served. Against
    /// clients that connect, send nothing and connect again as soon as they are
    /// closed (8 at a cap of 8, 256 at a cap of 64): a client of another
    /// address was served 100 of 100 times whether it waited 1, 10 or 50 ms
    /// after its connect (1, 0 and 0 before, at a cap of 8), and so were 100 of
    /// 100 `hlss://` clients of another address (18 and 1 before). A client of
    /// the same address that has not yet sent its request is closed in its
    /// turn: every `hlss://` client during its TLS handshake, and a plain
    /// client that waits a millisecond or more after its connect (at a cap of
    /// 64 against 256, in runs before and after this rule: 0 to 2 of 100
    /// `hlss://` clients served, 36 to 100 of 100 plain clients that waited 1
    /// ms, 1 of 100 that waited 10 ms, and 300 of 300 that sent their request
    /// with their connect).
    ///
    /// Still not bounded. A client that sends its requests back to back holds
    /// every place: its connections are never idle (each request carries the
    /// acknowledgment of the answer before) and never stalled (eight
    /// connections of one address sending `HEAD` requests one after another
    /// held 8 places of 8 for 10 s on loopback and 20 s at a 50 ms round trip,
    /// and every honest request was refused, from another address or the same;
    /// that is about 20 small requests a second for each place at a 50 ms round
    /// trip, about 5 000 a second at the default cap; with 100 ms between
    /// requests, newcomers got 99 of 100). A client with many addresses is as
    /// many sources, an IPv6 /56 or /48 or a block of IPv4 addresses as many
    /// strangers (nine clients that read nothing and connect again, at a cap of
    /// 8 with `write_timeout` 2 s: 67 to 68 of 100 served from one address, 19
    /// to 28 with the clients over two addresses, 1 to 3 with each on its own
    /// IPv4 address; holding every place so takes about `max_connections` new
    /// connections in each stall bound, about 85 a second at the defaults). A
    /// NAT or a reverse proxy is one source, whose keep-alive connections
    /// waiting between two requests are the first a newcomer from elsewhere
    /// takes (16 viewers behind one address and nobody else, pausing 1 s
    /// between requests, at a cap of 16: 9 of 169 requests met a connection
    /// closed under them, every retry succeeded, and newcomers of another
    /// address got 100 of 100). Viewers behind one address beyond the cap close
    /// each other's idle connections (20 viewers for 16 places: about one
    /// request in three, each retried). A client behind that address that reads
    /// nothing holds its place until `write_timeout`, and no viewer of the same
    /// address takes it, so a viewer that then finds every other place busy is
    /// refused and counted in `connections_refused_cap` (16 viewers and 4 such
    /// clients at a cap of 16: 1 request in about 1 400 failed after one
    /// retry). A client that takes a few bytes within every bound is not
    /// stalled and holds its place until `min_send_rate` judges it (clients
    /// that read 1.5 to 2 KB every 0.5 to 2 s over a 1 500-byte link: 8 to 11
    /// of 100 served), or for as long as it stays just above it (that no
    /// newcomer takes its place is read from the code, not measured). An
    /// `hlss://` client is idle during its handshake, so clients that read
    /// nothing and connect again take its place, from any address. On Windows,
    /// where only a connection never written to is idle, one request on each
    /// connection holds its place until `request_timeout`, so about 26 new
    /// connections a second would hold the default 256 (read from the code,
    /// not measured). Keep the default loopback bind, or put a reverse proxy
    /// in front of the server, when clients are not trusted. Behind a proxy,
    /// as on a loopback bind, every client is one source: no newcomer takes a
    /// stalled place, and the proxy's own limits are what keep one client from
    /// every place.
    pub max_connections: u64,
    /// How long the TLS handshake may take, and then each request head,
    /// each on its own (default 10 s). It also ends a keep-alive connection
    /// that sends no next request within it, counted from when the last
    /// response is in the kernel, not from when the client has it.
    pub request_timeout: Duration,
    /// How long a write may make no progress before the connection is
    /// reset (default 30 s); once the server has ended the connection, how
    /// long the client may take none of the bytes the kernel still holds.
    /// A client that reads slowly can take nothing for a second or more at a
    /// time, since its kernel may announce new room only in large steps (as
    /// macOS's does): a value of a second or two can reset a client that is
    /// reading. The default is far above that.
    pub write_timeout: Duration,
    /// The slowest a client may take a response, in bytes a second
    /// (default 32 KiB, 262 kbit/s of payload: a link must carry about
    /// 275 kbit/s (measured on Linux)); 0 turns the rule off. While the
    /// server sends a response's body, over each `write_timeout` the kernel
    /// must take at least this from it; the time between requests counts
    /// for nothing, and what the first write of a response takes does not
    /// count (what the next ones put into the kernel's buffer does). Only a
    /// response that outlasts the kernel's buffer and hyper's by a
    /// `write_timeout` is judged this way: hyper
    /// lets go of a body once the rest of it fits in its write buffer (up
    /// to seven 64 KiB chunks, about 450 KB), and the kernel holds about
    /// 420 KB more at the default `send_buffer` on Linux, so a response
    /// under about 0.9 MB is not, nor the last 0.9 MB of a larger one. Where
    /// the kernel's count of the bytes it holds is read (Linux, macOS and
    /// Windows 10, version 1703 or later), a
    /// connection the server has ended is held to it too, however small the
    /// response: over each `write_timeout` of its linger the client must take
    /// that much of what is left, or all of it when less is left. A client
    /// that takes less is reset and counted in `write_timeouts`, at most one
    /// more `write_timeout` after the window ends. A client can stay just above
    /// the rate while it makes the server's kernel hold several MB (see
    /// `send_buffer`), and with 0 one that takes a few bytes at a time after
    /// the server has ended the connection is not ended.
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
    /// on Linux and a distant one's up to the system's most. It limits what
    /// the kernel holds for a client that stops reading: at the default, 256
    /// stalled clients at once held 138 to 176 MB at the peak, receive buffers
    /// included (measured on Linux 7.0 at a 50 ms round trip, not a bound: one
    /// fast reader briefly held 3.1 MB alone). It does not limit a client that
    /// makes the kernel split the send queue into small pieces: one held up to
    /// 8.2 MB at the default. A check of the memory each connection holds is
    /// to follow in a later change. It is also the most the server hands the
    /// kernel in one write, so a value from 1 to 4 095 counts as 4 096:
    /// smaller writes would keep the server's one thread busy. Linux doubles
    /// the value set for its own bookkeeping and holds about 416 KiB at the
    /// default, which carries about 40 Mbit/s to a client 100 ms away
    /// (measured on Linux: 37 to 42 Mbit/s); where it is not doubled, about 21
    /// Mbit/s by arithmetic (256 KiB a round trip; not measured).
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

/// The least a `send_buffer` other than 0 counts as.
#[cfg(feature = "serve")]
const MIN_SEND_BUFFER: u64 = 4096;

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

    /// `send_buffer` as the server uses it: 0 for the kernel's own sizing,
    /// else at least [`MIN_SEND_BUFFER`].
    #[cfg(feature = "serve")]
    pub(crate) fn server_send_buffer(&self) -> u64 {
        match self.send_buffer {
            0 => 0,
            bytes => bytes.max(MIN_SEND_BUFFER),
        }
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
