//! Per-publisher stats, and the built-in HTTP server's.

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
        pub segments_written: u64,
        /// Total bytes accepted from the muxer across all segments.
        pub bytes_pushed_total: u64,
        /// Bytes in the currently-open segment (0 between cuts).
        pub open_segment_bytes: u64,
        /// Segments cut by the wall-clock hard-cap fallback (keyframe-driven
        /// flow only): the open segment outlived the cap because the producer
        /// stalled. A GOP longer than the target does not count; the mux
        /// publisher shell cuts it in media time.
        pub forced_cuts: u64,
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
        /// `max_connections` were open, none of them idle.
        pub connections_refused_cap: u64,
        /// Connections closed to give their place to a newcomer at the cap:
        /// each the oldest waiting for its first request or for the next
        /// with nothing of it in progress or in the kernel either way (see
        /// `HttpLimits::max_connections`). Where the server does not ask the
        /// kernel (neither Linux nor macOS), only a connection never written
        /// to is closed for a newcomer.
        pub connections_evicted: u64,
        /// Connections ended by `request_timeout`: the TLS handshake, a
        /// request head, or the idle time before the next request ran out.
        /// On Linux and macOS a keep-alive connection whose client is still
        /// taking the last response when the deadline comes is not counted;
        /// elsewhere it is.
        pub request_timeouts: u64,
        /// Request heads over `max_header_bytes` or `max_headers`, answered
        /// 431.
        pub heads_too_large: u64,
        /// Connections reset because the client took nothing for
        /// `write_timeout`, or less than `min_send_rate` over one, while the
        /// server wrote or after it had ended the connection. Where the
        /// server cannot count what its kernel still holds (neither Linux nor
        /// macOS), a client that took the whole response but kept its socket
        /// open is reset and counted here too, one `write_timeout` after the
        /// server ended the connection.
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
