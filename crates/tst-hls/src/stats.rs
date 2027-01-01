//! Per-publisher stats, and the built-in HTTP server's.

#[cfg(feature = "serve")]
use std::sync::Arc;

#[cfg(feature = "serve")]
use crate::http_server::Counters;

tst_core::binding_record! {
    /// Richer HLS-specific stats snapshot. For cross-publisher metrics use the
    /// publisher's own stats, which carry the universal counters instead.
    ///
    /// <!-- rust-only -->
    /// Cross-impl callers should use
    /// [`tst_core::publisher::PublisherStats`] instead.
    #[derive(Debug, Clone, Copy, Default)]
    #[non_exhaustive]
    pub struct HlsStats {
        /// Segment sequence numbers allocated so far, including the open segment.
        /// A segment given up after a failed write gives its number back, so
        /// this can go down.
        pub segments_written: u64,
        /// Total bytes accepted from the muxer across all segments.
        pub bytes_pushed_total: u64,
        /// Bytes in the currently-open segment (0 between cuts).
        pub open_segment_bytes: u64,
        /// Segments cut on the wall clock because the cuts that drive the
        /// stream did not come: no video access unit reached the mux
        /// publisher for a whole target duration while metadata or audio
        /// went on, or a caller that cuts by itself let a segment outlive
        /// the maximum segment duration. A GOP longer than the target does
        /// not count; the mux publisher shell cuts it in media time. Nor do
        /// the clock's cuts of a mux publisher that has had no video, whether
        /// or not its caller cuts as well, or of a relay whose caller never
        /// cuts.
        pub forced_cuts: u64,
        /// Segments cut on request whose duration rounded above the target
        /// duration, so that the playlist lists the target instead: the media
        /// duration given with the cut, or, for a cut without one, the time
        /// the segment was open. A segment that the clock or the end of the
        /// stream closes is held to the target without being counted.
        pub held_durations: u64,
    }
}

#[cfg(feature = "serve")]
tst_core::binding_record! {
    /// What the built-in HTTP server has done since it started: the
    /// connections it took and refused, and how many each limit of
    /// [`HttpLimits`] ended. Counted by the server as it goes and read
    /// without the publisher's lock.
    ///
    /// [`HttpLimits`]: crate::HttpLimits
    #[derive(Debug, Clone, Copy, Default)]
    #[non_exhaustive]
    pub struct HlsServerStats {
        /// Connections taken under the cap.
        pub connections_accepted: u64,
        /// Connections closed at once, nothing sent, because
        /// `max_connections` were open and none could give its place.
        /// Refusals rising while `connections_evicted` stays flat and
        /// `write_timeouts` rise can mean clients of one source that read
        /// nothing, such as behind a NAT or proxy: no newcomer of their own
        /// source takes their places. Where the server does not ask the
        /// kernel (neither Linux nor macOS) it can also mean clients of any
        /// source that take nothing of a connection the server has ended,
        /// which gives its place to no newcomer.
        pub connections_refused_cap: u64,
        /// Connections that gave their place to a newcomer at the cap (see
        /// `HttpLimits::max_connections`): an idle one, waiting for its
        /// first request or for the next with nothing of it in progress or
        /// in the kernel, closed; or one of another source than the
        /// newcomer's whose client had taken nothing for 3 s (or half of
        /// `write_timeout`, when shorter) while
        /// the server had bytes for it, reset. Where the server does not
        /// ask the kernel (neither Linux nor macOS), only a connection
        /// never written to is idle.
        pub connections_evicted: u64,
        /// Connections ended by `request_timeout`: the TLS handshake, a
        /// request head, or the idle time before the next request ran out.
        /// On Linux, macOS and Windows a keep-alive connection whose client
        /// is still taking the last response when the deadline comes is not
        /// counted; elsewhere it is.
        pub request_timeouts: u64,
        /// Request heads over `max_header_bytes` or `max_headers`, answered
        /// 431.
        pub heads_too_large: u64,
        /// Connections reset because the client took nothing for
        /// `write_timeout`, or less than `min_send_rate` over one, while the
        /// server wrote or after it had ended the connection. Where the
        /// server cannot count what its kernel still holds (other than
        /// Linux, macOS and Windows 10, version 1703 or later), a client
        /// that took the whole response but kept its socket open is counted
        /// here too, one `write_timeout` after the server ended the
        /// connection, and reset (on Windows closed in order).
        pub write_timeouts: u64,
        /// `accept` calls that failed: a connection reset while it waited
        /// to be taken, or the process out of file descriptors.
        pub accept_errors: u64,
        /// TLS handshakes that failed, a connection closed before it sent a
        /// byte (a port scan, a TCP health check) among them; one that ran
        /// out of time counts in `request_timeouts`.
        pub tls_handshake_failures: u64,
        /// Requests answered 401.
        pub auth_rejected: u64,
    }
}

/// A reader of the built-in HTTP server's [`HlsServerStats`] that does not
/// borrow the publisher: it never waits for a push, a cut or any other call
/// that holds the publisher, on any thread, and it keeps answering after the
/// publisher is finished, handed to a `MuxPublisher` or dropped (the counts
/// then stay where the server left them). Clones read the same counters.
/// Obtain it with [`HlsPublisher::server_stats_handle`] (take it before the
/// publisher moves into a `MuxPublisher`) or
/// [`HlsServerHandle::server_stats_handle`].
///
/// What a record guarantees: no counter ever decreases from one read to the
/// next. Each counter is read on its own, so a record read while the server
/// counts on another thread may show one counter ahead of another.
///
/// [`HlsPublisher::server_stats_handle`]: crate::HlsPublisher::server_stats_handle
/// [`HlsServerHandle::server_stats_handle`]: crate::HlsServerHandle::server_stats_handle
#[cfg(feature = "serve")]
#[derive(Clone)]
pub struct HlsServerStatsHandle(Arc<Counters>);

#[cfg(feature = "serve")]
impl HlsServerStatsHandle {
    pub(crate) fn new(counters: Arc<Counters>) -> Self {
        Self(counters)
    }

    /// The counters now; the same values the publisher's and the server
    /// handle's `server_stats` report.
    pub fn stats(&self) -> HlsServerStats {
        self.0.snapshot()
    }
}

#[cfg(feature = "serve")]
impl std::fmt::Debug for HlsServerStatsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HlsServerStatsHandle")
            .field(&self.stats())
            .finish()
    }
}
