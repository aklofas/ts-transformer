//! [`HttpLimits`]: the bounds the built-in HTTP server holds every client to.

use std::time::Duration;

/// The bounds the built-in HTTP server holds every client to.
///
/// Set them with [`HlsPublisherBuilder::http_limits`], the `with_*`
/// setters below, or the `hls://` URL keys of the same names
/// (`request_timeout` and `write_timeout` in milliseconds). With
/// [`HlsConfig::serve`] set, [`HlsConfig::validate`] refuses a zero in any
/// field; without a server they are ignored.
///
/// A connection holds one of the `max_connections` places from its accept
/// to its end. When the server ends a connection (after a `Connection:
/// close` or HTTP/1.0 response, at the head deadline, after a 431, or once
/// the client has ended its side), the connection keeps its place while the
/// kernel still holds bytes the client has not taken: the server shuts its
/// side, reads on and discards what the client still sends, and frees the
/// place once the client has taken every byte, or resets the connection
/// when the client takes nothing for `write_timeout`. A slow client still
/// reading gets every byte, and the kernel never holds unsent bytes for
/// more connections than the cap. Only Linux gives the server that count:
/// elsewhere the client's end of its side ends the wait with a close, so a
/// client that ends its side and reads nothing leaves its bytes in the
/// kernel, and a client still reading one `write_timeout` after the
/// server's end is reset.
///
/// [`HlsPublisherBuilder::http_limits`]: crate::HlsPublisherBuilder::http_limits
/// [`HlsConfig::serve`]: crate::HlsConfig::serve
/// [`HlsConfig::validate`]: crate::HlsConfig::validate
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpLimits {
    /// Connections served at once, one the server has ended and that still
    /// holds its place included (default 256). A connection over the cap is
    /// closed at once, with nothing sent.
    pub max_connections: usize,
    /// How long the TLS handshake may take, and then each request head,
    /// each on its own (default 10 s). It also ends a keep-alive connection
    /// that sends no next request within it, counted from when the last
    /// response is in the kernel, not from when the client has it.
    pub request_timeout: Duration,
    /// How long a write may make no progress before the connection is
    /// reset (default 30 s); once the server has ended the connection, how
    /// long the client may take none of the bytes the kernel still holds.
    pub write_timeout: Duration,
    /// The largest request head, start line included, in bytes (default
    /// 16 KiB). A larger one is answered 431 and the connection closed.
    pub max_header_bytes: usize,
    /// The most header lines in one request (default 64). More are answered
    /// 431 and the connection closed.
    pub max_headers: usize,
}

impl Default for HttpLimits {
    fn default() -> Self {
        Self {
            max_connections: 256,
            request_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(30),
            max_header_bytes: 16 * 1024,
            max_headers: 64,
        }
    }
}

impl HttpLimits {
    /// Sets `max_connections`; see the field's documentation.
    #[must_use]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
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

    /// Sets `max_header_bytes`; see the field's documentation.
    #[must_use]
    pub fn with_max_header_bytes(mut self, max_header_bytes: usize) -> Self {
        self.max_header_bytes = max_header_bytes;
        self
    }

    /// Sets `max_headers`; see the field's documentation.
    #[must_use]
    pub fn with_max_headers(mut self, max_headers: usize) -> Self {
        self.max_headers = max_headers;
        self
    }

    /// The first field that is zero, named.
    pub(crate) fn validate(&self) -> Option<String> {
        let zero = [
            ("max_connections", self.max_connections == 0),
            ("request_timeout", self.request_timeout.is_zero()),
            ("write_timeout", self.write_timeout.is_zero()),
            ("max_header_bytes", self.max_header_bytes == 0),
            ("max_headers", self.max_headers == 0),
        ];
        zero.iter()
            .find(|(_, z)| *z)
            .map(|(name, _)| format!("http_limits.{name} must be > 0"))
    }
}
