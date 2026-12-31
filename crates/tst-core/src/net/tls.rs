//! PEM loading for the rustls-based transports — `tcps://` (tst-tcp),
//! `hlss://` (tst-hls) and `rtsps://` (tst-rtp), and the bindings' trust
//! bundles. One loader, one error type; each caller maps [`TlsLoadError`]
//! into its own error. Behind the `tls` feature.

use std::path::Path;

use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// Why a certificate, key or trust bundle could not be loaded.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TlsLoadError {
    /// A PEM file could not be read.
    #[error("read {path}: {source}")]
    Read {
        /// The file as given.
        path: String,
        /// The read error.
        #[source]
        source: std::io::Error,
    },
    /// A PEM block did not parse.
    #[error("invalid PEM in {what}: {source}")]
    Pem {
        /// Which input (a path, or "the certificate PEM").
        what: String,
        /// The parse error.
        #[source]
        source: std::io::Error,
    },
    /// The input holds no certificate.
    #[error("no certificates in {what}")]
    NoCertificates {
        /// Which input.
        what: String,
    },
    /// The input holds no private key.
    #[error("no private key in {what}")]
    NoPrivateKey {
        /// Which input.
        what: String,
    },
    /// rustls refused a certificate as a trust anchor.
    #[error("certificate rejected as trust anchor: {0}")]
    TrustAnchor(rustls::Error),
    /// rustls refused the certificate chain and key as a server identity.
    #[error("ServerConfig build: {0}")]
    Config(rustls::Error),
}

/// Read a PEM certificate chain (leaf first) and a PEM private key (PKCS#8,
/// PKCS#1 or SEC1) from files and build a server config without client
/// authentication.
pub fn load_server_config(cert: &Path, key: &Path) -> Result<rustls::ServerConfig, TlsLoadError> {
    let read = |p: &Path| {
        std::fs::read(p).map_err(|source| TlsLoadError::Read {
            path: p.display().to_string(),
            source,
        })
    };
    let (cert_pem, key_pem) = (read(cert)?, read(key)?);
    build_server_config(
        &cert_pem,
        &cert.display().to_string(),
        &key_pem,
        &key.display().to_string(),
    )
}

/// [`load_server_config`] for PEM already in memory (the C binding's
/// `tst_rtsp_server_builder_tls_cert_pem` takes bytes).
pub fn server_config_from_pem(
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<rustls::ServerConfig, TlsLoadError> {
    build_server_config(cert_pem, "the certificate PEM", key_pem, "the key PEM")
}

fn build_server_config(
    cert_pem: &[u8],
    cert_what: &str,
    key_pem: &[u8],
    key_what: &str,
) -> Result<rustls::ServerConfig, TlsLoadError> {
    let certs = pem_blocks::<CertificateDer<'static>>(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| TlsLoadError::Pem {
            what: cert_what.into(),
            source,
        })?;
    if certs.is_empty() {
        return Err(TlsLoadError::NoCertificates {
            what: cert_what.into(),
        });
    }
    let key = pem_blocks::<PrivateKeyDer<'static>>(key_pem)
        .next()
        .transpose()
        .map_err(|source| TlsLoadError::Pem {
            what: key_what.into(),
            source,
        })?
        .ok_or_else(|| TlsLoadError::NoPrivateKey {
            what: key_what.into(),
        })?;
    rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(TlsLoadError::Config)
}

/// Every block of type `T` in `pem`. Blocks of other kinds are skipped, but a
/// damaged certificate, key, CRL or other known kind is an error for every `T`.
fn pem_blocks<T: PemObject + 'static>(pem: &[u8]) -> impl Iterator<Item = std::io::Result<T>> + '_ {
    // The reader form, on the slice itself: it keeps the line end in the line
    // an error quotes (`T::pem_slice_iter` drops it) and does not buffer a
    // second copy of a private key (`T::pem_reader_iter` does).
    pem::ReadIter::<_, T>::new(pem).map(|block| block.map_err(pem_error))
}

/// The parse error as [`TlsLoadError::Pem`] carries it. The text is written
/// here because `pem::Error` prints markers and lines as lists of byte values.
fn pem_error(e: pem::Error) -> std::io::Error {
    let text = match e {
        pem::Error::Io(e) => return e,
        pem::Error::MissingSectionEnd { end_marker } => {
            format!(
                "section end {:?} missing",
                String::from_utf8_lossy(&end_marker)
            )
        }
        pem::Error::IllegalSectionStart { line } => {
            format!(
                "illegal section start: {:?}",
                String::from_utf8_lossy(&line)
            )
        }
        pem::Error::Base64Decode(e) => e,
        other => format!("{other:?}"),
    };
    std::io::Error::new(std::io::ErrorKind::InvalidData, text)
}

/// Parse a PEM bundle of trust anchors (for verifying a private CA's server
/// certificate). A bundle with no certificate is an error.
pub fn load_root_store(pem: &[u8]) -> Result<rustls::RootCertStore, TlsLoadError> {
    let what = "the trust bundle";
    let mut roots = rustls::RootCertStore::empty();
    for cert in pem_blocks::<CertificateDer<'static>>(pem) {
        let cert = cert.map_err(|source| TlsLoadError::Pem {
            what: what.into(),
            source,
        })?;
        roots.add(cert).map_err(TlsLoadError::TrustAnchor)?;
    }
    if roots.is_empty() {
        return Err(TlsLoadError::NoCertificates { what: what.into() });
    }
    Ok(roots)
}

// rcgen (self-signed certificates) is a dev-dependency only off musl; see
// Cargo.toml.
#[cfg(all(test, not(target_env = "musl")))]
mod tests {
    use super::*;

    fn self_signed() -> (String, String) {
        let c = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        (c.cert.pem(), c.signing_key.serialize_pem())
    }

    #[test]
    fn a_self_signed_pair_builds_a_server_config_from_bytes_and_files() {
        let (cert, key) = self_signed();
        server_config_from_pem(cert.as_bytes(), key.as_bytes()).expect("from bytes");
        let dir = tempfile::tempdir().unwrap();
        let (cp, kp) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        std::fs::write(&cp, &cert).unwrap();
        std::fs::write(&kp, &key).unwrap();
        load_server_config(&cp, &kp).expect("from files");
    }

    #[test]
    fn each_failure_has_its_own_variant() {
        let (cert, key) = self_signed();
        let missing = std::path::Path::new("/nonexistent/tst-core-tls-test.pem");
        assert!(matches!(
            load_server_config(missing, missing),
            Err(TlsLoadError::Read { .. })
        ));
        assert!(matches!(
            server_config_from_pem(b"", key.as_bytes()),
            Err(TlsLoadError::NoCertificates { .. })
        ));
        assert!(matches!(
            server_config_from_pem(cert.as_bytes(), b""),
            Err(TlsLoadError::NoPrivateKey { .. })
        ));
        let garbage = b"-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n";
        assert!(matches!(
            load_root_store(garbage),
            Err(TlsLoadError::Pem { .. })
        ));
        assert!(matches!(
            load_root_store(b""),
            Err(TlsLoadError::NoCertificates { .. })
        ));
        assert_eq!(load_root_store(cert.as_bytes()).unwrap().len(), 1);
    }

    const RSA_CERT: &str = include_str!("../../tests/fixtures/tls/rsa-cert.pem");
    const RSA_PKCS1_KEY: &str = include_str!("../../tests/fixtures/tls/rsa-key.pkcs1.pem");
    const EC_CERT: &str = include_str!("../../tests/fixtures/tls/ec-cert.pem");
    const EC_SEC1_KEY: &str = include_str!("../../tests/fixtures/tls/ec-key.sec1.pem");

    /// A block whose body is not base64.
    fn damaged(label: &str) -> String {
        format!("-----BEGIN {label}-----\n!!!!\n-----END {label}-----\n")
    }

    /// A block whose body is base64 but not the DER its label promises.
    fn not_der(label: &str) -> String {
        format!("-----BEGIN {label}-----\nAAAA\n-----END {label}-----\n")
    }

    /// `pem` without its last line, the END marker.
    fn without_end(pem: &str) -> &str {
        &pem[..pem.rfind("-----END ").unwrap()]
    }

    /// The error's variant and text; a PEM error also keeps its I/O kind,
    /// which the transports hand on.
    fn failure(e: &TlsLoadError) -> String {
        let variant = match e {
            TlsLoadError::Read { .. } => "Read",
            TlsLoadError::Pem { source, .. } => {
                assert_eq!(source.kind(), std::io::ErrorKind::InvalidData, "{e}");
                "Pem"
            }
            TlsLoadError::NoCertificates { .. } => "NoCertificates",
            TlsLoadError::NoPrivateKey { .. } => "NoPrivateKey",
            TlsLoadError::TrustAnchor(_) => "TrustAnchor",
            TlsLoadError::Config(_) => "Config",
        };
        format!("{variant}: {e}")
    }

    /// The DER of each certificate a server with this config sends, read from
    /// a handshake with a client that trusts `root`.
    fn served_chain(config: rustls::ServerConfig, root: &str) -> Vec<Vec<u8>> {
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(load_root_store(root.as_bytes()).unwrap())
            .with_no_client_auth();
        let mut client =
            rustls::ClientConnection::new(client.into(), "localhost".try_into().unwrap()).unwrap();
        let mut server = rustls::ServerConnection::new(config.into()).unwrap();
        for _ in 0..8 {
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            let mut rest = &wire[..];
            while !rest.is_empty() {
                server.read_tls(&mut rest).unwrap();
                server.process_new_packets().unwrap();
            }
            let mut wire = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
            let mut rest = &wire[..];
            while !rest.is_empty() {
                client.read_tls(&mut rest).unwrap();
                client.process_new_packets().unwrap();
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());
        let chain = client.peer_certificates().unwrap();
        chain.iter().map(|c| c.to_vec()).collect()
    }

    /// The DER of a certificate rcgen wrote, and its PEM and key.
    struct Identity {
        der: Vec<u8>,
        cert: String,
        key: String,
    }

    fn identity() -> Identity {
        let c = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        Identity {
            der: c.cert.der().to_vec(),
            cert: c.cert.pem(),
            key: c.signing_key.serialize_pem(),
        }
    }

    #[test]
    fn a_certificate_file_serves_its_certificates_in_order_and_skips_other_blocks() {
        let (a, b) = (identity(), identity());
        let (cert, key) = (&a.cert, &a.key);
        let one = vec![a.der.clone()];
        let two = vec![a.der.clone(), b.der.clone()];
        for (input, pem, want) in [
            ("one certificate", cert.clone(), &one),
            ("two certificates", format!("{cert}{}", b.cert), &two),
            (
                "CRLF line ends",
                cert.replace("\r\n", "\n").replace('\n', "\r\n"),
                &one,
            ),
            (
                "CR line ends",
                cert.replace("\r\n", "\n").replace('\n', "\r"),
                &one,
            ),
            (
                "no line end after the last marker",
                cert.trim_end().to_string(),
                &one,
            ),
            (
                "text, a CRL and a key around the certificates",
                format!(
                    "subject: leaf\n{cert}\ntext\n{}{key}{}trailing text",
                    not_der("X509 CRL"),
                    b.cert
                ),
                &two,
            ),
            (
                "a damaged block of a kind the loader does not know",
                format!("{}{cert}", damaged("DH PARAMETERS")),
                &one,
            ),
        ] {
            let config = server_config_from_pem(pem.as_bytes(), key.as_bytes())
                .unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(&served_chain(config, cert), want, "{input}");
        }
    }

    #[test]
    fn a_certificate_file_without_a_usable_chain_says_why() {
        let Identity { der, cert, key } = identity();
        let what = "the certificate PEM";
        let none = format!("NoCertificates: no certificates in {what}");
        let pem = |text: &str| format!("Pem: invalid PEM in {what}: {text}");
        for (input, bytes, want) in [
            ("empty", Vec::new(), none.clone()),
            ("text", b"this is not a pem".to_vec(), none.clone()),
            ("DER", der, none.clone()),
            ("only a key", key.clone().into_bytes(), none.clone()),
            (
                "indented markers",
                format!(" {cert}").into_bytes(),
                none.clone(),
            ),
            (
                "a certificate under another label",
                cert.replace("CERTIFICATE", "TRUSTED CERTIFICATE")
                    .into_bytes(),
                none,
            ),
            (
                "a damaged body",
                damaged("CERTIFICATE").into_bytes(),
                pem("InvalidCharacter(33)"),
            ),
            (
                "a damaged certificate after a good one",
                format!("{cert}{}", damaged("CERTIFICATE")).into_bytes(),
                pem("InvalidCharacter(33)"),
            ),
            (
                "a damaged CRL after a good certificate",
                format!("{cert}{}", damaged("X509 CRL")).into_bytes(),
                pem("InvalidCharacter(33)"),
            ),
            (
                "no END",
                without_end(&cert).into(),
                pem("section end \"CERTIFICATE\" missing"),
            ),
            (
                "no END on an unknown block after a good certificate",
                format!("{cert}-----BEGIN DH PARAMETERS-----\nAAAA\n").into_bytes(),
                pem("section end \"DH PARAMETERS\" missing"),
            ),
            (
                "no END before a good certificate",
                format!("{}{EC_CERT}", without_end(EC_CERT)).into_bytes(),
                pem("PrematurePadding"),
            ),
            (
                "a cut BEGIN marker",
                b"-----BEGIN CERTIFICATE---\nAAAA\n-----END CERTIFICATE-----\n".to_vec(),
                pem("illegal section start: \"-----BEGIN CERTIFICATE---\\n\""),
            ),
            (
                "a cut BEGIN marker, CRLF",
                b"-----BEGIN CERTIFICATE---\r\nAAAA\r\n".to_vec(),
                pem("illegal section start: \"-----BEGIN CERTIFICATE---\\r\""),
            ),
            (
                "not DER",
                not_der("CERTIFICATE").into_bytes(),
                "Config: ServerConfig build: invalid peer certificate: BadEncoding".into(),
            ),
        ] {
            let e = server_config_from_pem(&bytes, key.as_bytes()).expect_err(input);
            assert_eq!(failure(&e), want, "{input}");
        }
    }

    #[test]
    fn the_first_private_key_of_each_kind_is_taken() {
        let (a, b) = (identity(), identity());
        for (input, cert, key) in [
            ("PKCS#8", &*a.cert, a.key.clone()),
            ("PKCS#1", RSA_CERT, RSA_PKCS1_KEY.into()),
            ("SEC1 behind its parameters", EC_CERT, EC_SEC1_KEY.into()),
            (
                "CRLF line ends",
                RSA_CERT,
                RSA_PKCS1_KEY.replace('\n', "\r\n"),
            ),
            ("two PKCS#8 keys", &*a.cert, format!("{}{}", a.key, b.key)),
            (
                "PKCS#8, then PKCS#1",
                &*a.cert,
                format!("{}{RSA_PKCS1_KEY}", a.key),
            ),
            (
                "PKCS#1, then PKCS#8",
                RSA_CERT,
                format!("{RSA_PKCS1_KEY}{}", a.key),
            ),
            (
                "SEC1, then PKCS#8",
                EC_CERT,
                format!("{EC_SEC1_KEY}{}", a.key),
            ),
            (
                "certificates before the key",
                &*a.cert,
                format!("{}text\n{}", a.cert, a.key),
            ),
            (
                "an encrypted key before the key",
                &*a.cert,
                format!("{}{}", not_der("ENCRYPTED PRIVATE KEY"), a.key),
            ),
            (
                "a damaged key after the key",
                &*a.cert,
                format!("{}{}", a.key, damaged("PRIVATE KEY")),
            ),
            (
                "no END on a block after the key",
                &*a.cert,
                format!("{}{}", a.key, without_end(&b.key)),
            ),
        ] {
            let config = server_config_from_pem(cert.as_bytes(), key.as_bytes())
                .unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(served_chain(config, cert).len(), 1, "{input}");
        }
    }

    #[test]
    fn a_key_file_without_a_usable_key_says_why() {
        let (a, b) = (identity(), identity());
        let what = "the key PEM";
        let none = format!("NoPrivateKey: no private key in {what}");
        let pem = |text: &str| format!("Pem: invalid PEM in {what}: {text}");
        let key_der = rcgen::KeyPair::from_pem(&a.key).unwrap().serialize_der();
        for (input, bytes, want) in [
            ("empty", Vec::new(), none.clone()),
            ("text", b"this is not a pem".to_vec(), none.clone()),
            ("DER", key_der, none.clone()),
            ("only certificates", format!("{}{}", a.cert, b.cert).into_bytes(), none.clone()),
            (
                "an encrypted PKCS#8 key",
                a.key.replace("PRIVATE KEY", "ENCRYPTED PRIVATE KEY").into_bytes(),
                none,
            ),
            (
                "an encrypted PKCS#1 key",
                b"-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\
                  DEK-Info: AES-128-CBC,00\n\nAAAA\n-----END RSA PRIVATE KEY-----\n"
                    .to_vec(),
                pem("InvalidCharacter(45)"),
            ),
            ("a damaged body", damaged("PRIVATE KEY").into_bytes(), pem("InvalidCharacter(33)")),
            (
                "a damaged key before a good one",
                format!("{}{}", damaged("EC PRIVATE KEY"), a.key).into_bytes(),
                pem("InvalidCharacter(33)"),
            ),
            (
                "a damaged certificate before a good key",
                format!("{}{}", damaged("CERTIFICATE"), a.key).into_bytes(),
                pem("InvalidCharacter(33)"),
            ),
            ("no END", without_end(&a.key).into(), pem("section end \"PRIVATE KEY\" missing")),
            (
                "a cut BEGIN marker",
                b"-----BEGIN PRIVATE KEY--\nAAAA\n-----END PRIVATE KEY-----\n".to_vec(),
                pem("illegal section start: \"-----BEGIN PRIVATE KEY--\\n\""),
            ),
            ("not DER", not_der("PRIVATE KEY").into_bytes(), "Config: ServerConfig build: unexpected error: failed to parse private key as RSA, ECDSA, or EdDSA".into()),
            (
                "another certificate's key before the right one",
                format!("{}{}", b.key, a.key).into_bytes(),
                "Config: ServerConfig build: keys may not be consistent: KeyMismatch".into(),
            ),
        ] {
            let e = server_config_from_pem(a.cert.as_bytes(), &bytes).expect_err(input);
            assert_eq!(failure(&e), want, "{input}");
        }
    }

    #[test]
    fn a_trust_bundle_gives_every_certificate_or_none() {
        let a = identity();
        let mut each = load_root_store(a.cert.as_bytes()).unwrap().roots;
        each.extend(load_root_store(EC_CERT.as_bytes()).unwrap().roots);
        assert_eq!(each.len(), 2);
        let good = format!(
            "text\n{}{}{}{EC_CERT}",
            a.cert,
            a.key,
            damaged("DH PARAMETERS")
        );
        assert_eq!(load_root_store(good.as_bytes()).unwrap().roots, each);

        let what = "the trust bundle";
        let none = format!("NoCertificates: no certificates in {what}");
        let pem = |text: &str| format!("Pem: invalid PEM in {what}: {text}");
        let among = |bad: String| format!("{}{bad}{EC_CERT}", a.cert).into_bytes();
        for (input, bytes, want) in [
            ("empty", Vec::new(), none.clone()),
            ("text", b"not a pem".to_vec(), none.clone()),
            ("DER", a.der.clone(), none.clone()),
            ("only a key", a.key.clone().into_bytes(), none),
            ("a damaged certificate among good ones", among(damaged("CERTIFICATE")), pem("InvalidCharacter(33)")),
            ("a damaged key among good ones", among(damaged("PRIVATE KEY")), pem("InvalidCharacter(33)")),
            ("not DER among good ones", among(not_der("CERTIFICATE")), "TrustAnchor: certificate rejected as trust anchor: invalid peer certificate: BadEncoding".into()),
            ("no END on the last", format!("{}{}", a.cert, without_end(EC_CERT)).into_bytes(), pem("section end \"CERTIFICATE\" missing")),
        ] {
            let e = load_root_store(&bytes).expect_err(input);
            assert_eq!(failure(&e), want, "{input}");
        }
    }

    #[test]
    fn a_failure_in_a_file_names_the_file() {
        let a = identity();
        let dir = tempfile::tempdir().unwrap();
        let (cp, kp) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        for (cert, key, want) in [
            (
                "",
                &*a.key,
                format!("NoCertificates: no certificates in {}", cp.display()),
            ),
            (
                &*a.cert,
                "",
                format!("NoPrivateKey: no private key in {}", kp.display()),
            ),
            (
                without_end(&a.cert),
                &*a.key,
                format!(
                    "Pem: invalid PEM in {}: section end \"CERTIFICATE\" missing",
                    cp.display()
                ),
            ),
            (
                &*a.cert,
                without_end(&a.key),
                format!(
                    "Pem: invalid PEM in {}: section end \"PRIVATE KEY\" missing",
                    kp.display()
                ),
            ),
        ] {
            std::fs::write(&cp, cert).unwrap();
            std::fs::write(&kp, key).unwrap();
            let e = load_server_config(&cp, &kp).expect_err(&want);
            assert_eq!(failure(&e), want);
        }
    }

    /// A fault with no text of its own reads as its name: from the parser
    /// only a block over 256 MiB gives one.
    #[test]
    fn a_fault_without_a_text_of_its_own_reads_as_its_name() {
        let e = pem_error(pem::Error::SectionTooLarge);
        assert_eq!(
            (e.kind(), e.to_string()),
            (
                std::io::ErrorKind::InvalidData,
                "SectionTooLarge".to_string()
            )
        );
    }
}
