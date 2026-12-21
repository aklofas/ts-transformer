//! Test helpers for the socket-opening WHEP tests. The viewer, the HTTP
//! client and the pump helpers live in `tst_test_helpers::whep_viewer`
//! (re-exported here); this module adds the media fixtures (a 30-frame
//! H.264 GOP, ST 0601 records) and the tests' own bounds.

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use str0m::crypto::from_feature_flags;
use str0m::ice::{StunMessage, TransId};
use tst_core::klv::st0601::{UasDatalinkLs, encode_to_vec};
pub use tst_test_helpers::whep_viewer::*;
use tst_webrtc::MountHandle;

#[cfg(feature = "tls")]
pub mod tls_certs;
pub mod ts;

/// How long a test waits for `WhepServer::stop` to report back: its
/// contract, a 1 s connect that wakes the accept thread plus at most 2 s
/// for each of its two threads. The test's own bound, not a timing
/// assertion on `stop`.
pub const STOP_REPORT: Duration = Duration::from_secs(5);

/// How long the viewers get to connect.
const CONNECT_WAIT: Duration = Duration::from_secs(5);

/// Pumps the viewers until each is connected and the server reports every
/// session on `m` connected.
pub fn connect_all(m: &MountHandle, viewers: &mut [TestViewer]) {
    let n = viewers.len();
    let ok = pump_all(
        viewers,
        |vs| {
            vs.iter().all(|v| v.connected)
                && m.sessions()
                    .iter()
                    .filter(|s| s.connected_for.is_some())
                    .count()
                    == n
        },
        CONNECT_WAIT,
    );
    let traces: Vec<String> = viewers.iter().map(TestViewer::trace).collect();
    assert!(ok, "viewers did not connect: {traces:?}");
}

/// The value of the first `a=<attr>:` line of `sdp`.
pub fn sdp_attr<'a>(sdp: &'a str, attr: &str) -> &'a str {
    let prefix = format!("a={attr}:");
    sdp.lines()
        .find_map(|l| l.trim_end().strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no a={attr} in the SDP"))
}

/// A binding request with `USE-CANDIDATE`, as a controlling viewer sends
/// it, authenticated with the server's password from `answer`.
pub fn binding_request(offer: &str, answer: &str) -> Vec<u8> {
    let username = format!(
        "{}:{}",
        sdp_attr(answer, "ice-ufrag"),
        sdp_attr(offer, "ice-ufrag")
    );
    let password = sdp_attr(answer, "ice-pwd");
    let msg = StunMessage::binding_request(&username, TransId::new(), true, 1, 0x6e00_01ff, true);
    let provider = from_feature_flags();
    let mut buf = vec![0; 1500];
    let n = msg
        .to_bytes(Some(password.as_bytes()), &mut buf, |k, p| {
            provider.sha1_hmac_provider.sha1_hmac(k, p)
        })
        .expect("the request encodes");
    buf.truncate(n);
    buf
}

/// Sends `request`, a binding request, from `sock` to `media` and reports
/// whether a binding success with its transaction id came back within
/// 500 ms: only the session the request reached answers it. Drains what
/// waits on `sock` first.
pub fn answered(media: SocketAddr, sock: &UdpSocket, request: &[u8]) -> bool {
    let mut buf = [0u8; 2048];
    sock.set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    while sock.recv_from(&mut buf).is_ok() {}
    sock.send_to(request, media).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(20)))
        .unwrap();
    let end = Instant::now() + Duration::from_millis(500);
    while Instant::now() < end {
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            // A binding success response: type 0x0101.
            if from == media && n >= 20 && buf[..2] == [0x01, 0x01] && buf[8..20] == request[8..20]
            {
                return true;
            }
        }
    }
    false
}

/// The 30-frame GOP: IDR first, then 29 P frames, each opened by an AUD.
const GOP: &[u8] = include_bytes!("h264/gop.h264");

/// The GOP fixture as (Annex-B access unit, is keyframe) pairs.
pub fn h264_gop() -> Vec<(Vec<u8>, bool)> {
    let starts: Vec<usize> = GOP
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 0, 1])
        .map(|(i, _)| i)
        .collect();
    let mut aus: Vec<(Vec<u8>, bool)> = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(GOP.len());
        let nal = &GOP[s..end];
        let nal_type = nal[4] & 0x1f;
        if nal_type == 9 || aus.is_empty() {
            aus.push((Vec::new(), false));
        }
        let au = aus.last_mut().expect("an access unit");
        au.0.extend_from_slice(nal);
        au.1 |= nal_type == 5;
    }
    aus
}

/// A minimal ST 0601 record whose platform heading is `i` degrees.
pub fn klv_record(i: u8) -> Vec<u8> {
    let ls = UasDatalinkLs {
        platform_heading_deg: Some(f64::from(i)),
        ..Default::default()
    };
    encode_to_vec(&ls).expect("the record encodes")
}
