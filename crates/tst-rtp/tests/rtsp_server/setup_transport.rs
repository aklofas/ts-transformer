//! A SETUP request's `Transport` header lists transport-specs in the
//! client's order of preference (RFC 2326 section 12.39, RFC 7826 section
//! 18.54). The server answers with the first one it can serve for the
//! mount, alone, and `461 Unsupported Transport` when it can serve none; a
//! list of one is answered as that spec always was, but for a profile other
//! than `RTP/AVP` and a `multicast` spec on a unicast mount, both 461 now.
//! The `rtsps://` twin is in `tls.rs`.

use std::net::UdpSocket;

use tst_rtp::{RtspServer, RtspServerBuilder};

use crate::fixtures::raw_rtsp::{make_muxer_cfg, try_header};
use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T};
use crate::udp_media::{reader_setup, started};

/// The status code of a response head.
fn status_code(resp: &str) -> u16 {
    resp.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// A plain server with `udp_media`'s mounts and a multicast mount `/mc`.
fn server_with_multicast() -> RtspServer {
    let server = started(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
    server
        .add_multicast_mount("/mc", make_muxer_cfg(), "rtp://239.0.0.1:5004")
        .unwrap();
    server
}

/// What a reader SETUP of `path` asking for `transport` is answered, on a
/// fresh connection: the status and the reply's `Transport`, if any.
fn answer(port: u16, path: &str, transport: &str) -> (u16, Option<String>) {
    let r = reader_setup(RawPublisher::connect(port), path, transport);
    (
        status_code(&r),
        try_header(&r, "Transport").map(str::to_owned),
    )
}

#[test]
fn a_listed_transport_is_answered_with_the_first_spec_the_server_can_serve() {
    let server = server_with_multicast();
    let port = server.local_addr().unwrap().port();
    // A port nobody sends to: only its number goes into the requests.
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let udp = format!("RTP/AVP;unicast;client_port={cp}-{}", cp.saturating_add(1));
    let tcp = "RTP/AVP/TCP;unicast;interleaved=0-1";
    let udp_answer = format!(
        "RTP/AVP;unicast;client_port={cp}-{};server_port=",
        cp.saturating_add(1)
    );
    for (path, asked, answered) in [
        ("/live", format!("{udp},{tcp}"), udp_answer.as_str()),
        ("/live", format!("{udp}, {tcp}"), udp_answer.as_str()),
        (
            "/live",
            format!("{tcp},{udp}"),
            "RTP/AVP/TCP;unicast;interleaved=",
        ),
        // A spec the server does not serve is passed over.
        (
            "/live",
            format!("RTP/SAVP;unicast;client_port=6000-6001,{tcp}"),
            "RTP/AVP/TCP;",
        ),
        (
            "/live",
            format!("RTP/AVP;multicast,{udp}"),
            udp_answer.as_str(),
        ),
        ("/live", format!("RTP/AVP;unicast,{tcp}"), "RTP/AVP/TCP;"),
        (
            "/mc",
            format!("{tcp},RTP/AVP;multicast"),
            "RTP/AVP;multicast;destination=",
        ),
        // A malformed spec is passed over when a later one can be served.
        (
            "/live",
            format!("RTP/AVP;unicast;client_port=9-8,{tcp}"),
            "RTP/AVP/TCP;",
        ),
        // A comma inside quotes separates nothing.
        (
            "/live",
            format!(
                "RTP/AVP;unicast;source=\"a,b\";client_port={cp}-{}",
                cp.saturating_add(1)
            ),
            udp_answer.as_str(),
        ),
    ] {
        let (st, transport) = answer(port, path, &asked);
        let transport = transport.unwrap_or_default();
        assert_eq!(st, 200, "{asked}");
        assert!(transport.starts_with(answered), "{asked} => {transport}");
        assert!(
            !transport.contains(','),
            "{asked} => {transport}: one spec alone"
        );
    }
    server.stop().unwrap();
}

/// A list none of whose specs the server can serve is answered with the
/// first spec's own refusal: 461 for one it does not serve, 400 for one
/// that is malformed. A 461 names no transport.
#[test]
fn a_list_the_server_can_serve_none_of_is_refused_as_its_first_spec() {
    let server = server_with_multicast();
    let port = server.local_addr().unwrap().port();
    for (path, asked, refused) in [
        (
            "/live",
            "RTP/SAVP;unicast;client_port=6000-6001,RTP/SAVP/TCP;interleaved=0-1",
            461,
        ),
        (
            "/live",
            "RTP/AVP;unicast,RTP/AVP;multicast;client_port=6000-6001",
            461,
        ),
        (
            "/live",
            "RTP/SAVP;unicast;client_port=6000-6001,RTP/AVP;client_port=9-8",
            461,
        ),
        (
            "/live",
            "RTP/AVP;client_port=9-8,RTP/SAVP;unicast;client_port=6000-6001",
            400,
        ),
        ("/mc", "RTP/AVP/TCP;interleaved=0-1,RTP/SAVP;multicast", 461),
    ] {
        let (st, transport) = answer(port, path, asked);
        assert_eq!((st, transport), (refused, None), "{asked}");
    }
    server.stop().unwrap();
}

/// RFC 7826 section 3.10 and Appendix C.1: `RTP/SAVP`, `RTP/AVPF` and
/// `RTP/SAVPF` are profiles of their own, and the server sends plain RTP
/// only: a spec in any profile other than `RTP/AVP` (over UDP or TCP, in
/// any case) is answered 461, not served as `RTP/AVP`.
#[test]
fn a_spec_in_another_profile_is_461() {
    let server = server_with_multicast();
    let port = server.local_addr().unwrap().port();
    for profile in [
        "RTP/SAVP",
        "RTP/SAVPF",
        "RTP/AVPF",
        "rtp/savp",
        "RAW/RAW/UDP",
    ] {
        let asked = format!("{profile};unicast;client_port=6000-6001");
        assert_eq!(answer(port, "/live", &asked), (461, None), "{asked}");
    }
    assert_eq!(answer(port, "/mc", "RTP/SAVP;multicast"), (461, None));
    for profile in ["rtp/avp", "RTP/AVP/UDP", "Rtp/Avp/Udp"] {
        let asked = format!("{profile};unicast;client_port=6000-6001");
        assert_eq!(answer(port, "/live", &asked).0, 200, "{asked}");
    }
    assert_eq!(
        answer(port, "/live", "rtp/avp/tcp;unicast;interleaved=0-1").0,
        200
    );
    server.stop().unwrap();
}

/// A spec that asks for multicast delivery is served only by a multicast
/// mount: a unicast mount answers it 461 instead of serving unicast UDP.
/// A multicast mount serves its group to a unicast or unmarked spec, as
/// before (this library's client asks `unicast` and plays the group).
#[test]
fn a_multicast_spec_is_served_only_by_a_multicast_mount() {
    let server = server_with_multicast();
    let port = server.local_addr().unwrap().port();
    for asked in [
        "RTP/AVP;multicast;client_port=6000-6001",
        "RTP/AVP;multicast",
        "RTP/AVP/UDP;Multicast;client_port=6000-6001",
    ] {
        assert_eq!(answer(port, "/live", asked), (461, None), "{asked}");
    }
    for asked in [
        "RTP/AVP;multicast",
        "RTP/AVP;unicast;client_port=6000-6001",
        "RTP/AVP;client_port=6000-6001",
    ] {
        let (st, transport) = answer(port, "/mc", asked);
        assert_eq!(st, 200, "{asked}");
        assert!(
            transport
                .unwrap_or_default()
                .starts_with("RTP/AVP;multicast;"),
            "{asked}"
        );
    }
    server.stop().unwrap();
}

/// The publisher's SETUP is read the same way: the first spec of its list
/// the server can serve, `mode=record` taken from that spec.
#[test]
fn a_publisher_list_is_answered_with_the_first_spec_the_server_can_serve() {
    let server = started(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
    let port = server.local_addr().unwrap().port();
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let udp = format!(
        "RTP/AVP;unicast;client_port={cp}-{};mode=record",
        cp.saturating_add(1)
    );
    let tcp = "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record";
    let udp_answer = format!(
        "RTP/AVP;unicast;client_port={cp}-{};server_port=",
        cp.saturating_add(1)
    );
    for (mount, asked, answered) in [
        ("/pub", format!("{udp},{tcp}"), udp_answer.as_str()),
        (
            "/pub2",
            format!("RTP/AVP;multicast;mode=record,RTP/AVP;unicast;mode=record,{tcp}"),
            "RTP/AVP/TCP;unicast;interleaved=",
        ),
        (
            "/pub3",
            format!(
                "RTP/SAVP;unicast;client_port=6000-6001;mode=record,{udp},\
                 RTP/AVP;unicast;client_port=6002-6003;mode=record"
            ),
            udp_answer.as_str(),
        ),
    ] {
        let mut p = RawPublisher::connect(port);
        assert_eq!(p.announce(mount, SDP_MP2T), 200);
        let req = format!(
            "SETUP {}/streamid=0 RTSP/1.0\r\nCSeq: 9\r\nTransport: {asked}\r\n\r\n",
            p.uri(mount)
        );
        p.write_raw(req.as_bytes());
        let r = p.read_responses(1);
        let transport = try_header(&r, "Transport").unwrap_or_default();
        assert_eq!(status_code(&r), 200, "{asked}\n{r}");
        assert!(transport.starts_with(answered), "{asked} => {transport}");
        assert!(
            transport.ends_with(";mode=record"),
            "{asked} => {transport}"
        );
    }
    server.stop().unwrap();
}

/// The transport is chosen before the reader's state is checked: a reader
/// that plays or is paused, set up again, reads `461` for a transport the
/// server cannot serve and `455` for one it can.
#[test]
fn a_playing_or_paused_readers_second_setup_reads_461_for_a_transport_it_cannot_serve() {
    let server = server_with_multicast();
    let port = server.local_addr().unwrap().port();
    // A port nobody sends to: only its number goes into the requests.
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let udp = format!("RTP/AVP;unicast;client_port={cp}-{}", cp.saturating_add(1));
    let savp = format!("RTP/SAVP;unicast;client_port={cp}-{}", cp.saturating_add(1));
    let mut p = RawPublisher::connect(port);
    let live = p.uri("/live");
    let ask = |p: &mut RawPublisher, request: String| {
        p.write_raw(request.as_bytes());
        p.read_responses(1)
    };
    let setup = |cseq: u32, transport: &str| {
        format!("SETUP {live}/trackID=0 RTSP/1.0\r\nCSeq: {cseq}\r\nTransport: {transport}\r\n\r\n")
    };
    let r = ask(&mut p, setup(1, &udp));
    assert_eq!(status_code(&r), 200, "{r}");
    let sid = try_header(&r, "Session")
        .and_then(|s| s.split(';').next())
        .unwrap()
        .to_owned();
    let mut cseq = 1;
    for method in ["PLAY", "PAUSE"] {
        cseq += 1;
        let r = ask(
            &mut p,
            format!("{method} {live} RTSP/1.0\r\nCSeq: {cseq}\r\nSession: {sid}\r\n\r\n"),
        );
        assert_eq!(status_code(&r), 200, "{method}: {r}");
        for (transport, want) in [(&savp, 461), (&udp, 455)] {
            cseq += 1;
            let r = ask(&mut p, setup(cseq, transport));
            assert_eq!(status_code(&r), want, "after {method}, {transport}: {r}");
        }
    }
    server.stop().unwrap();
}

/// The `server_port` pair of a UDP SETUP reply.
fn server_port_pair(transport: &str) -> (u16, u16) {
    let pair = transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("server_port="))
        .unwrap_or_else(|| panic!("server_port in {transport}"));
    let (rtp, rtcp) = pair.split_once('-').expect("an RTP-RTCP pair");
    (rtp.parse().unwrap(), rtcp.parse().unwrap())
}

/// RFC 3550 section 11: RTP SHOULD use an even port and RTCP the next one
/// up, and a client that derives the pair from one port by that rule sends
/// its RTCP to the even port's neighbour. Every pair a UDP SETUP is
/// answered with, a reader's and a publisher's, is even with RTCP on the
/// next port. Kernel picks are odd about half the time, so 16 of each
/// would all be even by chance once in 2^32 runs.
#[test]
fn every_udp_server_port_pair_is_even_with_rtcp_on_the_next_port() {
    let server = started(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
    let port = server.local_addr().unwrap().port();
    // A port nobody sends to: only its number goes into the requests.
    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cp = client.local_addr().unwrap().port();
    let mut pairs = Vec::new();
    // Each reader keeps its connection, so its pair stays allocated and the
    // next SETUP gets a fresh one.
    let mut readers = Vec::new();
    for _ in 0..16 {
        let mut p = RawPublisher::connect(port);
        let req = format!(
            "SETUP {}/trackID=0 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP;unicast;client_port={cp}-{}\r\n\r\n",
            p.uri("/live"),
            cp.saturating_add(1)
        );
        p.write_raw(req.as_bytes());
        let r = p.read_responses(1);
        assert_eq!(status_code(&r), 200, "{r}");
        pairs.push((
            "reader",
            server_port_pair(try_header(&r, "Transport").unwrap()),
        ));
        readers.push(p);
    }
    // One publish mount takes one publisher at a time: each TEARDOWN frees
    // the slot for the next.
    for _ in 0..16 {
        let mut p = RawPublisher::connect(port);
        assert_eq!(p.announce("/pub", SDP_MP2T), 200);
        let (status, ports) = p.setup_udp("/pub", "streamid=0", cp);
        assert_eq!(status, 200);
        pairs.push(("publisher", ports.expect("server_port in the reply")));
        assert_eq!(p.teardown("/pub"), 200);
    }
    let wrong: Vec<_> = pairs
        .iter()
        .filter(|(_, (rtp, rtcp))| rtp % 2 != 0 || u32::from(*rtcp) != u32::from(*rtp) + 1)
        .collect();
    assert!(
        wrong.is_empty(),
        "pairs that are not even-odd neighbours: {wrong:?}"
    );
    drop(readers);
    server.stop().unwrap();
}
