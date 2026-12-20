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
/// [`HlsPublisherBuilder::http_limits`]: crate::HlsPublisherBuilder::http_limits
/// [`HlsConfig::serve`]: crate::HlsConfig::serve
/// [`HlsConfig::validate`]: crate::HlsConfig::validate
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HttpLimits {
    /// Connections served at once (default 256). A connection over the cap
    /// is closed at once, with nothing sent.
    pub max_connections: usize,
    /// How long the TLS handshake may take, and then each request head,
    /// each on its own (default 10 s). It also closes a keep-alive
    /// connection that sends no next request within it.
    pub request_timeout: Duration,
    /// How long a write may make no progress before the connection is
    /// reset (default 30 s).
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
