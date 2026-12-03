#![allow(clippy::field_reassign_with_default)]

use crate::fixtures::rtsp_loopback_server::*;

#[test]
fn basic_auth_succeeds() {
    let mut cfg = FixtureConfig::default();
    cfg.auth = AuthMode::Basic;
    let h = FixtureHandle::spawn(cfg);
    let url = format!("rtsp://admin:secret@127.0.0.1:{}/test", h.port);
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let _opts = client.options().unwrap();
    let _sdp = client.describe().unwrap();
    drop(client);
    drop(h);
}

#[test]
fn digest_md5_auth_succeeds() {
    let mut cfg = FixtureConfig::default();
    cfg.auth = AuthMode::DigestMd5;
    let h = FixtureHandle::spawn(cfg);
    let url = format!("rtsp://admin:secret@127.0.0.1:{}/test", h.port);
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let _sdp = client.describe().unwrap();
    drop(client);
    drop(h);
}

#[test]
fn digest_sha256_auth_succeeds() {
    let mut cfg = FixtureConfig::default();
    cfg.auth = AuthMode::DigestSha256;
    let h = FixtureHandle::spawn(cfg);
    let url = format!("rtsp://admin:secret@127.0.0.1:{}/test", h.port);
    let mut client = tst_rtp::RtspClient::connect(&url).unwrap();
    let _sdp = client.describe().unwrap();
    drop(client);
    drop(h);
}

// --- Which credentials a URL's userinfo gives a challenge's answer ---
//
// Each row runs against a peer that answers `401` to a DESCRIBE without
// `Authorization`, once challenging Basic and once Digest, and checks the
// header the peer received on the retry.

mod userinfo {
    use std::io::{ErrorKind, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use base64::Engine as _;
    use tst_rtp::{RtspClient, RtspClientBuilder, RtspError, SecretString};
    use tst_test_helpers::timing::scaled;

    use crate::fixtures::md5_hex;
    use crate::fixtures::raw_rtsp::try_header;
    use crate::fixtures::raw_rtsp_server::digest_param as param;
    use crate::fixtures::raw_rtsp_server::{SDP_BODY, cseq_of, method_of};
    use crate::fixtures::wait_for;

    #[derive(Clone, Copy, Debug)]
    enum Challenge {
        Basic,
        Digest,
    }

    impl Challenge {
        fn www_authenticate(self) -> &'static str {
            match self {
                Challenge::Basic => r#"Basic realm="x""#,
                Challenge::Digest => r#"Digest realm="x", nonce="n""#,
            }
        }
    }

    /// The next request on `sock`, or `None` once the client has closed it.
    fn next_request(sock: &mut TcpStream, buf: &mut Vec<u8>) -> Option<String> {
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let req = String::from_utf8_lossy(&buf[..pos + 4]).into_owned();
                buf.drain(..pos + 4);
                return Some(req);
            }
            let mut chunk = [0u8; 4096];
            match sock.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::ConnectionReset => return None,
                Err(e) => panic!("peer read: {e}"),
            }
        }
    }

    /// A peer that answers a DESCRIBE without `Authorization` with `401`
    /// and `challenge`, a DESCRIBE with one with an SDP, and anything else
    /// with `200`. Returns every request it read once the client closes.
    fn challenging_peer(challenge: Challenge) -> (u16, JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            // A client that fails before connecting fails the row here
            // instead of hanging it.
            listener.set_nonblocking(true).unwrap();
            let mut sock = wait_for(scaled(Duration::from_secs(10)), || {
                match listener.accept() {
                    Ok((sock, _)) => Some(sock),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => None,
                    Err(e) => panic!("peer accept: {e}"),
                }
            });
            sock.set_nonblocking(false).unwrap();
            sock.set_read_timeout(Some(scaled(Duration::from_secs(10))))
                .unwrap();
            let mut buf = Vec::new();
            let mut seen = Vec::new();
            while let Some(req) = next_request(&mut sock, &mut buf) {
                let cseq = cseq_of(&req);
                let answer = match (method_of(&req), try_header(&req, "authorization")) {
                    ("DESCRIBE", None) => format!(
                        "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\nWWW-Authenticate: {}\r\n\r\n",
                        challenge.www_authenticate()
                    ),
                    ("DESCRIBE", Some(_)) => format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{}",
                        SDP_BODY.len(),
                        String::from_utf8_lossy(SDP_BODY)
                    ),
                    _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n"),
                };
                seen.push(req);
                // The client may already have gone (after `AuthFailed`).
                let _ = sock.write_all(answer.as_bytes());
            }
            seen
        });
        (port, peer)
    }

    /// DESCRIBE `rtsp://<userinfo>127.0.0.1:<port>/live` against a peer
    /// challenging with `challenge`, through the builder when `auth` is
    /// set. Returns the call's result and every request the peer read.
    fn describe(
        challenge: Challenge,
        userinfo: &str,
        auth: Option<(&str, &str)>,
    ) -> (Result<(), RtspError>, Vec<String>) {
        let (port, peer) = challenging_peer(challenge);
        let url = format!("rtsp://{userinfo}127.0.0.1:{port}/live");
        let result = (|| {
            let mut client = match auth {
                None => RtspClient::connect(&url)?,
                Some((user, password)) => RtspClientBuilder::new(&url)?
                    .no_auto_keepalive(true)
                    .auth(user, SecretString::new(password.into()))
                    .connect()?,
            };
            client.describe().map(drop)
        })();
        (result, peer.join().unwrap())
    }

    fn describes_of(requests: &[String]) -> Vec<&String> {
        requests
            .iter()
            .filter(|r| method_of(r) == "DESCRIBE")
            .collect()
    }

    /// The retry answers the challenge with `user` and `password`.
    fn answers_with(
        challenge: Challenge,
        userinfo: &str,
        auth: Option<(&str, &str)>,
        user: &str,
        password: &str,
    ) {
        let (result, requests) = describe(challenge, userinfo, auth);
        let describes = describes_of(&requests);
        result.unwrap_or_else(|e| panic!("{challenge:?} {userinfo:?}: {e:?}"));
        assert_eq!(
            describes.len(),
            2,
            "one DESCRIBE and its retry: {describes:?}"
        );
        assert_eq!(try_header(describes[0], "authorization"), None);
        let authorization = try_header(describes[1], "authorization")
            .unwrap_or_else(|| panic!("the retry has no Authorization: {}", describes[1]));
        match challenge {
            Challenge::Basic => {
                let pair =
                    base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
                assert_eq!(authorization, format!("Basic {pair}"));
            }
            Challenge::Digest => {
                let uri = describes[1].split_whitespace().nth(1).unwrap();
                assert_eq!(param(authorization, "username"), user);
                assert_eq!(param(authorization, "realm"), "x");
                assert_eq!(param(authorization, "nonce"), "n");
                assert_eq!(param(authorization, "uri"), uri);
                let ha1 = md5_hex(&format!("{user}:x:{password}"));
                let ha2 = md5_hex(&format!("DESCRIBE:{uri}"));
                assert_eq!(
                    param(authorization, "response"),
                    md5_hex(&format!("{ha1}:n:{ha2}"))
                );
            }
        }
    }

    /// No request carries `Authorization` and the call ends in `AuthFailed`.
    fn never_answers(challenge: Challenge, userinfo: &str) {
        let (result, requests) = describe(challenge, userinfo, None);
        assert!(
            matches!(result, Err(RtspError::AuthFailed)),
            "{challenge:?} {userinfo:?}: {result:?}"
        );
        assert_eq!(describes_of(&requests).len(), 1, "no retry: {requests:?}");
        for request in &requests {
            assert_eq!(try_header(request, "authorization"), None, "{request}");
        }
    }

    #[test]
    fn basic_user_and_password() {
        answers_with(Challenge::Basic, "u:p@", None, "u", "p");
    }

    #[test]
    fn digest_user_and_password() {
        answers_with(Challenge::Digest, "u:p@", None, "u", "p");
    }

    #[test]
    fn basic_user_and_empty_password() {
        answers_with(Challenge::Basic, "u:@", None, "u", "");
    }

    #[test]
    fn digest_user_and_empty_password() {
        answers_with(Challenge::Digest, "u:@", None, "u", "");
    }

    #[test]
    fn basic_user_without_password_answers_with_an_empty_one() {
        answers_with(Challenge::Basic, "u@", None, "u", "");
    }

    #[test]
    fn digest_user_without_password_answers_with_an_empty_one() {
        answers_with(Challenge::Digest, "u@", None, "u", "");
    }

    #[test]
    fn basic_no_userinfo_never_answers() {
        never_answers(Challenge::Basic, "");
    }

    #[test]
    fn digest_no_userinfo_never_answers() {
        never_answers(Challenge::Digest, "");
    }

    #[test]
    fn basic_percent_encoded_pair_is_decoded() {
        answers_with(Challenge::Basic, "u%40x:p%3As@", None, "u@x", "p:s");
    }

    #[test]
    fn digest_percent_encoded_pair_is_decoded() {
        answers_with(Challenge::Digest, "u%40x:p%3As@", None, "u@x", "p:s");
    }

    #[test]
    fn basic_builder_auth_overrides_the_url() {
        answers_with(Challenge::Basic, "u:p@", Some(("b", "q")), "b", "q");
    }

    #[test]
    fn digest_builder_auth_overrides_the_url() {
        answers_with(Challenge::Digest, "u:p@", Some(("b", "q")), "b", "q");
    }

    // `RtspUrl::parse` accepts both and records an empty user name.

    #[test]
    fn basic_empty_user_with_password_never_answers() {
        never_answers(Challenge::Basic, ":p@");
    }

    #[test]
    fn digest_empty_user_with_password_never_answers() {
        never_answers(Challenge::Digest, ":p@");
    }

    #[test]
    fn basic_empty_userinfo_never_answers() {
        never_answers(Challenge::Basic, "@");
    }

    #[test]
    fn digest_empty_userinfo_never_answers() {
        never_answers(Challenge::Digest, "@");
    }
}

// --- A nonce that goes stale between the challenge and the retry ---

#[cfg(feature = "rtsp-server")]
mod stale_nonce {
    use std::io::{Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use secrecy::SecretString;
    use tst_rtp::{RtspClient, RtspServerBuilder};

    use crate::fixtures::raw_rtsp::make_muxer_cfg;

    /// A nonce the server never issued.
    const FOREIGN_NONCE: &str = "f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0";

    /// Copy `from` to `to` until `from` ends, noting what passed in `seen`.
    fn copy(mut from: TcpStream, mut to: TcpStream, seen: &Mutex<Vec<u8>>) {
        let mut buf = [0u8; 4096];
        loop {
            match from.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    seen.lock().unwrap().extend_from_slice(&buf[..n]);
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to.shutdown(Shutdown::Write);
    }

    /// The server's first message, whole, with its challenge's nonce
    /// replaced by [`FOREIGN_NONCE`].
    fn first_message_with_a_foreign_nonce(from: &mut TcpStream) -> Vec<u8> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match from.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return head,
            }
        }
        let text = String::from_utf8(head).unwrap();
        let at = text
            .find("nonce=\"")
            .expect("the first reply is a Digest challenge")
            + 7;
        let end = at + text[at..].find('"').unwrap();
        format!("{}{FOREIGN_NONCE}{}", &text[..at], &text[end..]).into_bytes()
    }

    /// A relay to `server` for one connection that swaps the nonce of the
    /// server's first challenge. Returns its port, what the client and the
    /// server wrote, and the thread to join once both ends have closed.
    #[allow(clippy::type_complexity)]
    fn relay_swapping_the_first_nonce(
        server: SocketAddr,
    ) -> (
        u16,
        Arc<Mutex<Vec<u8>>>,
        Arc<Mutex<Vec<u8>>>,
        JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = Arc::new(Mutex::new(Vec::new()));
        let downstream = Arc::new(Mutex::new(Vec::new()));
        let (up, down) = (upstream.clone(), downstream.clone());
        let relay = std::thread::spawn(move || {
            let (client, _) = listener.accept().unwrap();
            let server = TcpStream::connect(server).unwrap();
            let (mut from_server, mut to_client) =
                (server.try_clone().unwrap(), client.try_clone().unwrap());
            let downward = std::thread::spawn(move || {
                let first = first_message_with_a_foreign_nonce(&mut from_server);
                down.lock().unwrap().extend_from_slice(&first);
                if to_client.write_all(&first).is_ok() {
                    copy(from_server, to_client, &down);
                }
            });
            copy(client, server, &up);
            let _ = downward.join();
        });
        (port, upstream, downstream, relay)
    }

    /// RFC 7616 section 3.3: an answer under a nonce the server does not
    /// take is refused with `stale=true` and a new nonce, and is to be
    /// answered again without asking for the credentials. This library's
    /// server does so; the relay makes the client's retry answer a nonce
    /// the server never issued.
    #[test]
    fn a_nonce_gone_stale_at_the_retry_is_answered_against_our_server() {
        let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        b.auth_digest_md5("test-realm", "admin", SecretString::new("secret".into()));
        let server = b.build().unwrap();
        let _mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
        server.start().unwrap();
        let (port, upstream, downstream, relay) =
            relay_swapping_the_first_nonce(server.local_addr().unwrap());

        let url = format!("rtsp://admin:secret@127.0.0.1:{port}/live");
        let mut client = RtspClient::connect(&url).unwrap();
        let sdp = client
            .describe()
            .expect("the answer under the server's new nonce is accepted");
        assert!(!sdp.media.is_empty());
        // The next request starts from the nonce the server gave last.
        client.options().unwrap();
        drop(client);
        server.stop().ok();
        relay.join().unwrap();

        let sent = String::from_utf8(upstream.lock().unwrap().clone()).unwrap();
        let received = String::from_utf8_lossy(&downstream.lock().unwrap()).into_owned();
        let describes: Vec<&str> = sent
            .split("\r\n\r\n")
            .filter(|m| m.starts_with("DESCRIBE "))
            .collect();
        assert_eq!(describes.len(), 3, "{sent}");
        assert!(!describes[0].contains("Authorization"), "{sent}");
        assert!(describes[1].contains(FOREIGN_NONCE), "{sent}");
        assert!(!describes[2].contains(FOREIGN_NONCE), "{sent}");
        assert_eq!(received.matches(" 401 ").count(), 2, "{received}");
        assert!(received.contains("stale=true"), "{received}");
    }
}
