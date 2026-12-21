//! A self-signed certificate for the tst-tcp test binaries that include
//! this file with `#[path]`. It is not a test target of its own (Cargo
//! discovers only `tests/*.rs` and `tests/*/main.rs`).

use std::sync::Arc;

/// A self-signed `localhost` certificate: the server's config and the
/// client's `ca=` file (kept while the directory lives).
pub struct Certs {
    dir: tempfile::TempDir,
    pub server: Arc<rustls::ServerConfig>,
}

impl Certs {
    pub fn new() -> Self {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("self-signed cert");
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("cert.pem"), cert.cert.pem()).expect("write cert.pem");
        let server = tst_core::net::tls::server_config_from_pem(
            cert.cert.pem().as_bytes(),
            cert.signing_key.serialize_pem().as_bytes(),
        )
        .expect("server config");
        Self {
            dir,
            server: Arc::new(server),
        }
    }

    /// A `tcps://` URL to `port` on `localhost` that trusts this certificate.
    pub fn url(&self, port: u16) -> String {
        format!(
            "tcps://localhost:{port}?ca={}",
            self.dir.path().join("cert.pem").display()
        )
    }
}
