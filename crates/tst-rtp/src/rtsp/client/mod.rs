//! `RtspClient` sync facade.
//!
//! The control connection (plain TCP for `rtsp://`, rustls over TCP for
//! `rtsps://`) belongs to one thread, `tst-rtsp-client` (see `driver`),
//! which reads it all the time, writes requests and keepalive pings, and
//! hands interleaved media to the receiver. The request methods run on
//! the caller's thread: they hand a request to that thread and wait for
//! its reply.

pub mod builder;
mod control_url;
pub(crate) mod driver;
pub(crate) mod engine;
pub(crate) mod life;
pub(crate) mod media_queue;
pub mod options_describe;
pub mod play;
pub mod push;
pub mod session;
pub(crate) mod setup;
pub(crate) mod stream;
pub(crate) mod teardown;
#[cfg(all(test, target_os = "linux"))]
mod test_sockets;
pub(crate) mod tls;

use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use crate::error::RtspError;
use crate::url::{RtspScheme, RtspUrl};
use driver::{Command, DriverHandle};
use engine::{ClientEngine, Credentials, EngineConfig};
use secrecy::SecretString;
use tst_core::cancel::FlagCancel;
use tst_core::net::udp_socket::set_socket_buffers;
use tst_core::transport::EndReason;

/// Queued control-connection bytes the peer takes none of for this long
/// end the stream (`Io(TimedOut)`); also the write timeout of each socket
/// write of the `rtsps://` handshake.
pub(crate) const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an ended connection keeps what its peer has not acknowledged,
/// unless the builder says otherwise.
pub(crate) const UNDELIVERED_TIMEOUT: Duration = Duration::from_secs(10);

/// Longest a request's reply wait sleeps before it re-checks the cancel
/// flag and the request deadline.
pub(crate) const REQUEST_POLL_TICK: Duration = Duration::from_millis(100);

/// How long [`RtspClient::close`] waits for the client's thread to end.
const CLOSE_JOIN_BOUND: Duration = Duration::from_secs(2);

/// The bound [`RtspClient::close`] and `Drop` give their TEARDOWN.
const CLOSE_TEARDOWN_BOUND: Duration = Duration::from_millis(500);

/// Sync RTSP client. One instance per server.
///
/// Construct via [`Self::connect`] / [`Self::connect_with`], then drive
/// the session: `options` / `describe` / `setup_mp2t_auto` (or the
/// explicit `setup*` variants) / `play` / `pause` / `teardown`.
/// To publish instead, call [`Self::announce`], [`Self::setup_record`]
/// and [`Self::record`], which turns the client into the
/// [`RtspPush`](push::RtspPush) that sends.
/// End it with [`Self::close`]: with a session open it writes TEARDOWN
/// and waits for the reply (500 ms at most), then waits for the client's
/// thread (2 s at most). Dropping the client sets its cancel, writes
/// TEARDOWN without waiting for the reply, and tells the thread to stop
/// without waiting for it.
///
/// Keepalive pings are written by the client's own thread at half the
/// session timeout, retuned to the one SETUP learns, on a client from
/// [`Self::connect`], [`Self::connect_with`] or [`Self::connect_with_roots`]
/// as on one from [`RtspClientBuilder`](crate::RtspClientBuilder), whose
/// [`no_auto_keepalive`](crate::RtspClientBuilder::no_auto_keepalive) is
/// the way to a client without them. A ping is `GET_PARAMETER` once a
/// session exists and the server's `Public` lists it, `OPTIONS` otherwise
/// (and for good once the server refuses a ping with `405` or `501`); after
/// an accepted PLAY it goes to that PLAY's URI. A `GET_PARAMETER` ping
/// answered `454` does not expire the session by itself: one `OPTIONS`
/// ping that names the session follows at once, and its answer decides
/// (`454` again: expired; anything else: the pings are `OPTIONS` from then
/// on). They go out one at a time: while a ping is still waiting for the
/// connection to take its bytes, the next one is not queued behind it.
///
/// A client holds one session at a time and may hold several one after
/// the other. A SETUP on a client whose session is over (torn down,
/// whatever the server answered; expired; ended by the server) starts a
/// new one, and each is a whole session: it is pinged as the first was (a
/// cadence the caller chose and its wish for no pings hold for every one),
/// [`Self::is_session_alive`] is true for it, and its receivers read its
/// own end reason, while a receiver of an earlier session keeps reading
/// that session's. The cancel is the client's and is for ever. After the
/// server has expired a session (a ping answered `454`) and before a new
/// SETUP, OPTIONS and DESCRIBE no longer name it, PLAY and PAUSE fail with
/// that `454` ([`RtspError::Protocol`], the server's reason phrase) without
/// a request, and TEARDOWN is still written under its id. A UDP session's
/// RTCP socket closes, and its receiver reports stop, when the session
/// ends for the client: at a TEARDOWN whatever its answer, at an expiry,
/// when the server ends the session, and at the latest when the next
/// session starts.
///
/// Requests the server sends on the control connection are answered by
/// the client's thread and never reach a caller: `200 OK` to `OPTIONS`,
/// `GET_PARAMETER`, `REDIRECT` and a teardown notice, `501 Not Implemented`
/// to every other request. At most
/// 16 replies wait for the connection to take them, whatever else waits
/// behind them; a request that arrives beyond them is not answered. Two
/// requests end the session at once, whether or not their reply is
/// written. The server's teardown notice, an RTSP/1.0 `ANNOUNCE` whose
/// `Notice` header carries the code 5402 (this library's server
/// sends it when it stops or a mount is removed), ends it with the reason
/// `CleanTeardown`. A `REDIRECT` ends it with
/// [`EndReason::Redirected`], which carries the request's `Location`
/// without a user name or password; the client does not follow it, the
/// caller connects a new client to the location. Either applies when it
/// names this client's session or no session. After either, the pings
/// stop, [`Self::is_session_alive`] reads false, a TCP-interleaved
/// receiver's stream ends (after a redirect as a failure once), and a
/// publisher's sends fail as after the peer's close while its `close()`
/// still writes TEARDOWN and reports that TEARDOWN's own result. RTSP/2.0
/// has no such notice in `PLAY_NOTIFY`; a server's own `TEARDOWN` request
/// is answered `501` and ends nothing before the server closes.
///
/// # Send
///
/// This type is `Send`: moving it to a dedicated receive/watchdog thread
/// is a supported, documented use — a regression here is a breaking
/// change.
#[derive(Debug)]
pub struct RtspClient {
    /// Negotiated URL — caller can re-parse for re-connects.
    pub(crate) url: RtspUrl,
    /// Session ID from the most recent SETUP success. None before
    /// SETUP / after TEARDOWN.
    pub(crate) session_id: Option<String>,
    /// The base and the aggregate URI of the last DESCRIBE answer, and the
    /// SETUP URIs of the session: which URI each request goes to.
    pub(crate) controls: control_url::Controls,
    /// Cancel flag — set by `RtspCancelHandle::cancel` to end a request's
    /// reply wait.
    pub(crate) cancel: FlagCancel,
    /// Per-request response deadline
    /// ([`crate::RtspClientBuilder::request_timeout`]); `None` = unbounded.
    pub(crate) request_timeout: Option<Duration>,
    /// The life of the client's current session. Its end reason, first
    /// writer wins, is written by the client's thread, and with `Cancelled`
    /// by `Drop` and by a TEARDOWN sent on a cancelled client; each media's
    /// [`session::RtspSession`] gets a slot of its own that also takes
    /// what ends the session. Its dead flag is set by the client's thread
    /// when the session is known dead (the control connection ended, a
    /// keepalive ping was answered `454` or could not be encoded, the
    /// server ended the session), the end reason recorded first, and when
    /// the thread itself ends, however it ends. This is the life of the
    /// client's first session, and of a publisher's only one; a session
    /// that starts after another has a life of its own
    /// ([`Self::current_life`]).
    pub(crate) life: life::SessionLife,
    /// Where the client's thread puts the life of a session that starts
    /// after another.
    pub(crate) later_life: life::LaterLife,
    /// The client's I/O thread.
    pub(crate) driver: DriverHandle,
    /// The control socket's local address, which an announced description
    /// names as its origin; `None` when the socket did not tell.
    pub(crate) local_ip: Option<IpAddr>,
    /// The address the control socket is connected to.
    pub(crate) peer_ip: IpAddr,
    /// Whether the caller gave the addresses to dial
    /// ([`crate::RtspClientBuilder::connect_to`]): the client then resolves
    /// no name and joins no group a SETUP reply names.
    pub(crate) dials_given_addrs: bool,
    /// Which senders a UDP session takes media from
    /// ([`crate::RtspClientBuilder::media_source`]).
    pub(crate) media_source: builder::RtspMediaSource,
    /// The local port range of a UDP session's media sockets
    /// ([`crate::RtspClientBuilder::udp_port_range`]).
    pub(crate) udp_port_range: Option<(u16, u16)>,
    /// Each live UDP session's SETUP URI and where [`Self::play`] publishes
    /// what a PLAY reply names for its stream.
    pub(crate) play_seqs: PlaySeqs,
    /// The route each media of the session is set up on, by its SETUP URI.
    pub(crate) pull_routes: setup::PullRoutes,
    /// The multicast groups the session's media joined.
    pub(crate) multicast_groups: setup::GroupMemberships,
    /// Frames the peer sent on the RTP channel of a track this side sends
    /// on, counted by the client's thread.
    pub(crate) frames_dropped_inbound: Arc<AtomicU64>,
    /// Bytes lost when the ended connection was reset because its peer had
    /// not acknowledged them.
    pub(crate) undelivered: Arc<AtomicU64>,
    /// How many PLAYs this client sent, raised before each is written.
    /// Cloned into [`session::RtspSession`] and from there into the MPEG-TS
    /// receiver, whose one-SSRC latch (on a TCP-interleaved session, and on a
    /// pinned UDP session, where only a packet in the window of the PLAY
    /// reply's `seq=` takes it) arms
    /// one switch at each raise: a server may start a new source at every
    /// PLAY, and its first packet is then taken at once. The client's
    /// thread reads it too: after a raise the next sender report may
    /// re-anchor a route.
    pub(crate) play_generation: Arc<AtomicU64>,
    /// The tracks of an accepted ANNOUNCE, until RECORD hands them to the
    /// [`push::RtspPush`].
    pub(crate) push: Option<push::Announced>,
}

/// [`RtspClient::play_seqs`]. Its `Debug` says how many: the URIs carry the
/// server's query.
#[derive(Default)]
pub(crate) struct PlaySeqs(Vec<(String, std::sync::Weak<crate::transport::PlaySeq>)>);

impl std::fmt::Debug for PlaySeqs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PlaySeqs").field(&self.0.len()).finish()
    }
}

impl std::ops::Deref for PlaySeqs {
    type Target = Vec<(String, std::sync::Weak<crate::transport::PlaySeq>)>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for PlaySeqs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// `WWW-Authenticate` challenge cache + `qop=auth` nonce-count pair.
///
/// Never split them: an `nc` allocation must pair with the challenge
/// (nonce) it is sent with, or a challenge rotation could repeat an `nc`
/// for a reused nonce, which a `qop=auth` server rejects as a replay
/// (RFC 7616 §3.4).
#[derive(Debug, Default)]
pub(crate) struct AuthState {
    /// Cached challenge from the most recent 401.
    pub(crate) challenge: Option<String>,
    /// Monotonic nonce-count for the CURRENT challenge; reset to 0
    /// when a *different* challenge is cached (a new nonce restarts
    /// the count at 1).
    pub(crate) nc: u32,
    /// Which challenge schemes this client may answer.
    pub(crate) schemes: crate::rtsp::auth::AuthSchemes,
}

impl AuthState {
    /// Cache `www_auth` as the current challenge, resetting the
    /// nonce-count when the challenge changed (a new nonce restarts the
    /// count at 1 — RFC 7616 §3.4).
    pub(crate) fn cache_challenge(&mut self, www_auth: String) {
        if self.challenge.as_deref() != Some(www_auth.as_str()) {
            self.nc = 0;
        }
        self.challenge = Some(www_auth);
    }
}

/// Millisecond count of `d`, saturating at `u64::MAX`. A plain
/// `as_millis() as u64` cast silently truncates for durations past
/// ~584 million years — a hostile-but-spec-legal `Session: timeout=`
/// near `u64::MAX` seconds would wrap the derived keepalive cadence
/// into a tiny value and turn the pinger into a hot loop.
pub(crate) fn duration_ms_saturating(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Feed `data` as bytes read from the control connection, once in 7-byte
/// slices and once whole, to each of three fresh client engines:
///
/// - a pull client with interleaved channels 0/1 installed, one OPTIONS
///   (CSeq 1) waiting for its reply and one keepalive ping (CSeq 2)
///   waiting for its own;
/// - a pull client with a SETUP (CSeq 1) waiting for the reply that
///   installs its route, and a ping (CSeq 2): a `200` with an interleaved
///   `Transport` and a `Session` installs it, and frames behind the reply
///   are media;
/// - a publish client recording two tracks (channels 0/1 and 2/3, session
///   `fuzz`) after scripted `200` replies to ANNOUNCE, two SETUPs and
///   RECORD (CSeq 1 to 4), with an OPTIONS (CSeq 5) and a ping (CSeq 6)
///   waiting.
///
/// Besides not panicking, the engines keep three rules: media comes only
/// from a route a SETUP reply or the setup installed, a publish client
/// hands out no media, and it stays recording, with media allowed, until
/// its session or stream ends.
//
// `#[doc(hidden)] pub` for the fuzz workspace's `rtsp_client_pump_framing`
// target. Not part of the crate's stable public API.
#[doc(hidden)]
pub fn fuzz_client_engine_input(data: &[u8]) {
    let start = std::time::Instant::now();
    let now = start
        .checked_add(fuzz_engines::PING_INTERVAL)
        .unwrap_or(start);
    for kind in fuzz_engines::KINDS {
        let mut sliced = kind.build(start, now);
        let mut watch = fuzz_engines::Watch::default();
        for chunk in data.chunks(7) {
            sliced.handle_input(chunk, now);
            watch.drain(kind, &mut sliced);
        }
        let mut whole = kind.build(start, now);
        whole.handle_input(data, now);
        fuzz_engines::Watch::default().drain(kind, &mut whole);
    }
}

/// The engines [`fuzz_client_engine_input`] feeds, and the rules it checks.
mod fuzz_engines {
    use std::time::{Duration, Instant};

    use crate::rtsp::message::RtspMethod;

    use super::engine::{
        ClientEngine, EngineConfig, Event, PushPhase, ReplyOutcome, RequestSpec, RouteId,
        RouteKind, SetupRoute,
    };

    pub(super) const PING_INTERVAL: Duration = Duration::from_millis(100);

    const URI: &str = "rtsp://fuzz.invalid/live";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Kind {
        OptionsWaiting,
        SetupWaiting,
        Recording,
    }

    pub(super) const KINDS: [Kind; 3] = [Kind::OptionsWaiting, Kind::SetupWaiting, Kind::Recording];

    /// The replies that take a publish client to recording, in order, for
    /// the requests of [`record_requests`]: CSeq 1 to 4.
    const RECORD_REPLIES: [&[u8]; 4] = [
        b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n",
        b"RTSP/1.0 200 OK\r\nCSeq: 2\r\nSession: fuzz;timeout=60\r\n\
          Transport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
        b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nSession: fuzz;timeout=60\r\n\
          Transport: RTP/AVP/TCP;unicast;interleaved=2-3;mode=record\r\n\r\n",
        b"RTSP/1.0 200 OK\r\nCSeq: 4\r\nSession: fuzz\r\n\r\n",
    ];

    fn request(method: RtspMethod, headers: Vec<(&'static str, String)>) -> RequestSpec {
        RequestSpec {
            method,
            uri: URI.to_string(),
            headers,
            body: None,
            announce_tracks: None,
            setup: None,
        }
    }

    /// A SETUP asking for `channels` interleaved, installed under `route`.
    fn setup(route: SetupRoute, channels: &str) -> RequestSpec {
        let mode = if route.kind == RouteKind::Push {
            ";mode=record"
        } else {
            ""
        };
        RequestSpec {
            setup: Some(route),
            ..request(
                RtspMethod::Setup,
                vec![(
                    "transport",
                    format!("RTP/AVP/TCP;unicast;interleaved={channels}{mode}"),
                )],
            )
        }
    }

    /// ANNOUNCE of two tracks, a recording SETUP of each, RECORD.
    fn record_requests() -> [RequestSpec; 4] {
        let push = |id| SetupRoute {
            id: RouteId(id),
            kind: RouteKind::Push,
        };
        [
            RequestSpec {
                announce_tracks: Some(2),
                ..request(RtspMethod::Announce, Vec::new())
            },
            setup(push(0), "0-1"),
            setup(push(1), "2-3"),
            request(RtspMethod::Record, vec![("session", "fuzz".to_string())]),
        ]
    }

    impl Kind {
        pub(super) fn build(self, start: Instant, now: Instant) -> ClientEngine {
            let mut e = ClientEngine::new(EngineConfig {
                uri: URI.to_string(),
                version: crate::url::RtspVersion::V1_0,
                user_agent: "tst-rtp-fuzz".to_string(),
                credentials: None,
                schemes: crate::rtsp::auth::AuthSchemes::default(),
            });
            let pull = SetupRoute {
                id: RouteId(0),
                kind: RouteKind::Pull,
            };
            let waiting = match self {
                Kind::OptionsWaiting => {
                    let _ = e.install_route(pull, 0, 1);
                    request(RtspMethod::Options, Vec::new())
                }
                Kind::SetupWaiting => setup(pull, "0-1"),
                Kind::Recording => {
                    for (spec, reply) in record_requests().into_iter().zip(RECORD_REPLIES) {
                        let txn = e.submit(spec, None, start).expect("a publish request");
                        e.handle_input(reply, start);
                        let taken = std::iter::from_fn(|| e.poll_event()).any(
                            |ev| matches!(ev, Event::Reply { txn: t, result: Ok(_) } if t == txn),
                        );
                        assert!(taken, "a scripted publish reply was not taken: {e:?}");
                    }
                    while e.poll_transmit().is_some() {}
                    assert_eq!(e.push_phase(), Some(PushPhase::Recording));
                    request(RtspMethod::Options, Vec::new())
                }
            };
            e.submit(waiting, None, start)
                .expect("the request that waits");
            e.enable_keepalive(Some(PING_INTERVAL), start);
            e.handle_timeout(now, false);
            e
        }
    }

    /// What one engine has handed out so far.
    #[derive(Default)]
    pub(super) struct Watch {
        /// A SETUP reply installed a route.
        installed: bool,
    }

    impl Watch {
        /// Take every event and transmit `e` holds, checking the rules.
        pub(super) fn drain(&mut self, kind: Kind, e: &mut ClientEngine) {
            while let Some(ev) = e.poll_event() {
                match ev {
                    Event::Reply {
                        result: Ok(ReplyOutcome { setup: Some(_), .. }),
                        ..
                    } => self.installed = true,
                    Event::Media { .. } => assert!(
                        match kind {
                            Kind::OptionsWaiting => true,
                            Kind::SetupWaiting => self.installed,
                            Kind::Recording => false,
                        },
                        "{kind:?}: media from a route that was not installed for pulling"
                    ),
                    _ => {}
                }
            }
            while e.poll_transmit().is_some() {}
            if kind == Kind::Recording {
                let phase = e.push_phase();
                assert!(
                    matches!(phase, Some(PushPhase::Recording | PushPhase::Ended)),
                    "a recording publish client moved to {phase:?}"
                );
                assert_eq!(e.media_allowed(), phase == Some(PushPhase::Recording));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::rtsp::client::engine::SetupAccepted;

        fn events(e: &mut ClientEngine) -> Vec<Event> {
            std::iter::from_fn(|| e.poll_event()).collect()
        }

        fn rtp_frame(channel: u8) -> Vec<u8> {
            let mut f = vec![b'$', channel, 0, 16];
            f.extend_from_slice(&[0x80, 33, 0, 1, 0, 0, 0, 9, 0, 0, 0, 7]);
            f.extend_from_slice(&[0x47, 1, 2, 3]);
            f
        }

        fn rtcp_frame(channel: u8) -> Vec<u8> {
            let mut f = vec![b'$', channel, 0, 8];
            f.extend_from_slice(&[0x80, 201, 0, 1, 0, 0, 0, 5]);
            f
        }

        #[test]
        fn the_recording_engine_records_with_two_push_routes() {
            let t = Instant::now();
            let mut e = Kind::Recording.build(t, t + PING_INTERVAL);
            assert_eq!(e.push_phase(), Some(PushPhase::Recording));
            assert!(e.media_allowed());
            // RTP on either route's RTP channel is dropped, RTCP on either
            // RTCP channel is the route's.
            let input = [rtp_frame(0), rtp_frame(2), rtcp_frame(1), rtcp_frame(3)].concat();
            e.handle_input(&input, t);
            let ev = events(&mut e);
            assert!(
                matches!(
                    ev.as_slice(),
                    [
                        Event::InboundDropped,
                        Event::InboundDropped,
                        Event::Rtcp {
                            route: RouteId(0),
                            ..
                        },
                        Event::Rtcp {
                            route: RouteId(1),
                            ..
                        },
                    ]
                ),
                "{ev:?}"
            );
        }

        #[test]
        fn the_setup_engine_installs_its_route_from_the_reply() {
            let t = Instant::now();
            let mut e = Kind::SetupWaiting.build(t, t + PING_INTERVAL);
            // Before the reply, a frame on channel 0 has no route.
            e.handle_input(&rtp_frame(0), t);
            assert!(events(&mut e).is_empty());
            let reply = b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nSession: s1\r\n\
                Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n";
            e.handle_input(&[&reply[..], &rtp_frame(0)].concat(), t);
            let ev = events(&mut e);
            assert!(
                matches!(
                    ev.as_slice(),
                    [
                        Event::Reply {
                            result: Ok(ReplyOutcome {
                                setup: Some(SetupAccepted {
                                    route: RouteId(0),
                                    rtp_channel: 0,
                                    rtcp_channel: 1,
                                }),
                                ..
                            }),
                            ..
                        },
                        Event::Media {
                            route: RouteId(0),
                            ..
                        },
                    ]
                ),
                "{ev:?}"
            );
        }

        /// Each engine waits on the request and the ping its description
        /// names, under those CSeq values: the seeds answer them by number.
        #[test]
        fn each_engine_waits_on_its_request_and_its_ping() {
            for (kind, request, ping) in [
                (Kind::OptionsWaiting, 1, 2),
                (Kind::SetupWaiting, 1, 2),
                (Kind::Recording, 5, 6),
            ] {
                let t = Instant::now();
                let mut e = kind.build(t, t + PING_INTERVAL);
                let ok = |cseq: u32| format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n");
                e.handle_input(ok(ping).as_bytes(), t);
                assert!(events(&mut e).is_empty(), "{kind:?}");
                assert_eq!(e.counters().keepalive_responses, 1, "{kind:?}");
                e.handle_input(ok(request).as_bytes(), t);
                let ev = events(&mut e);
                assert!(
                    matches!(ev.as_slice(), [Event::Reply { .. }]),
                    "{kind:?}: {ev:?}"
                );
                assert_eq!(e.counters().unmatched_replies, 0, "{kind:?}");
            }
        }

        /// The committed seeds of `rtsp_client_pump_framing` run through
        /// the entry. A packaged crate carries no fuzz directory: there
        /// the test has nothing to read.
        #[test]
        fn the_fuzz_seeds_keep_the_rules() {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fuzz/seeds/rtsp_client_pump_framing");
            if !dir.exists() {
                return;
            }
            let mut seeds = 0;
            for entry in std::fs::read_dir(&dir).unwrap() {
                let data = std::fs::read(entry.unwrap().path()).unwrap();
                crate::rtsp::client::fuzz_client_engine_input(&data);
                seeds += 1;
            }
            assert!(seeds > 0, "no seed in {}", dir.display());
        }
    }
}

/// Cancel handle for the RTSP client. Covers the control plane; the
/// transport plane (post-PLAY RTP data) uses its own
/// [`crate::RtpCancelHandle`] returned from the
/// [`crate::RtpRecvTransport`].
/// Obtain it from the owner's `cancel_handle()`; a handle built with
/// `new()` or `Default` is read by nothing.
pub type RtspCancelHandle = tst_core::cancel::FlagCancel;

/// Per-connection knobs carried from [`RtspClientBuilder`](crate::RtspClientBuilder)
/// into the connect path. Internal — the public `connect`/`connect_with`/
/// `connect_with_roots` entry points use [`ConnectParams::default`].
pub(crate) struct ConnectParams {
    /// TCP connect timeout.
    pub(crate) connect_timeout: Duration,
    /// Socket read timeout during the `rtsps://` handshake (each read is
    /// bounded by it or the time left on the connect budget).
    pub(crate) read_timeout: Duration,
    /// Per-request response deadline (`RtspClientBuilder::request_timeout`);
    /// `None` = unbounded.
    pub(crate) request_timeout: Option<Duration>,
    /// `User-Agent:` header value sent on every outbound request.
    pub(crate) user_agent: String,
    /// Which `WWW-Authenticate` schemes the client may answer.
    pub(crate) auth_schemes: crate::rtsp::auth::AuthSchemes,
    /// Which senders a UDP session takes media from.
    pub(crate) media_source: builder::RtspMediaSource,
    /// The local port range of a UDP session's media sockets; `None`: a
    /// pair the operating system picks.
    pub(crate) udp_port_range: Option<(u16, u16)>,
    /// `SO_SNDBUF` of the control connection (`RtspClientBuilder::sndbuf`);
    /// `None` leaves the system's buffer alone.
    pub(crate) sndbuf: Option<usize>,
    /// The checked addresses dialled in place of resolving the URL's host
    /// (`RtspClientBuilder::connect_to`).
    pub(crate) connect_to: Option<Vec<SocketAddr>>,
    /// How long the ended connection keeps what its peer has not
    /// acknowledged; then it is reset.
    pub(crate) undelivered_timeout: Duration,
    /// Gets a clone of the control socket before the client's thread
    /// takes it, so a test can read or set its options.
    #[cfg(test)]
    pub(crate) socket_probe: Option<std::sync::mpsc::Sender<TcpStream>>,
    /// Handed to the client's thread: see `driver::Shared::exit_gate`.
    #[cfg(test)]
    pub(crate) exit_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    /// Handed to the client's thread: see `driver::Shared::drop_gate`.
    #[cfg(test)]
    pub(crate) drop_gate: Option<(std::sync::mpsc::Sender<bool>, std::sync::mpsc::Receiver<()>)>,
    /// The thread's write-stall bound in place of [`CONTROL_WRITE_TIMEOUT`].
    #[cfg(test)]
    pub(crate) write_stall: Option<Duration>,
    /// Handed to the client's thread: see `driver::Shared::done_gate`.
    #[cfg(test)]
    pub(crate) done_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    /// The places of ended connections in place of the process's own.
    #[cfg(test)]
    pub(crate) tail_places: Option<driver::TailPlaces>,
}

impl Default for ConnectParams {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_millis(100),
            request_timeout: Some(Duration::from_secs(10)),
            user_agent: "tst-rtp/0.1".into(),
            auth_schemes: crate::rtsp::auth::AuthSchemes::default(),
            media_source: builder::RtspMediaSource::default(),
            udp_port_range: None,
            sndbuf: None,
            connect_to: None,
            undelivered_timeout: UNDELIVERED_TIMEOUT,
            #[cfg(test)]
            socket_probe: None,
            #[cfg(test)]
            exit_gate: None,
            #[cfg(test)]
            drop_gate: None,
            #[cfg(test)]
            write_stall: None,
            #[cfg(test)]
            done_gate: None,
            #[cfg(test)]
            tail_places: None,
        }
    }
}

/// The least part of the connect budget a later address is dialled with:
/// `TcpStream::connect_timeout` waits in whole milliseconds on Unix, so a
/// smaller one would overrun.
const MIN_DIAL_SHARE: Duration = Duration::from_millis(1);

/// Dial `addrs` in turn until one connects, within one `budget` that ends
/// at `deadline` (`None`: past what an `Instant` holds). Each address gets
/// what is left divided by the addresses left; the first is always dialled,
/// and a later one whose part is under [`MIN_DIAL_SHARE`] ends the walk.
/// The error is the last dial's.
fn dial_in_turn<T>(
    addrs: &[SocketAddr],
    budget: Duration,
    deadline: Option<Instant>,
    mut dial: impl FnMut(&SocketAddr, Duration) -> std::io::Result<T>,
) -> std::io::Result<(T, SocketAddr)> {
    let mut last = std::io::Error::from(std::io::ErrorKind::AddrNotAvailable);
    for (index, addr) in addrs.iter().enumerate() {
        let left = match deadline {
            Some(deadline) if index > 0 => deadline.saturating_duration_since(Instant::now()),
            _ => budget,
        };
        let share = left / u32::try_from(addrs.len() - index).unwrap_or(u32::MAX);
        if index > 0 && share < MIN_DIAL_SHARE {
            break;
        }
        match dial(addr, share) {
            Ok(connected) => return Ok((connected, *addr)),
            Err(e) => last = e,
        }
    }
    Err(last)
}

impl RtspClient {
    /// Connect to an `rtsp://` or `rtsps://` URL. The `rtsps://` scheme
    /// requires the `tls` cargo feature; otherwise it returns
    /// [`RtspError::Tls`]. The client pings as one from
    /// [`RtspClientBuilder`](crate::RtspClientBuilder) with its defaults
    /// does.
    ///
    /// # Errors
    ///
    /// - [`RtspError::Url`] if the URL cannot be parsed.
    /// - [`RtspError::Io`] on socket-level failure (DNS, refused, etc.).
    /// - [`RtspError::Tls`] if the URL scheme is `rtsps://` and the
    ///   `tls` cargo feature is not enabled, or on rustls handshake
    ///   failure (server name validation, untrusted cert, etc.).
    pub fn connect(url: &str) -> Result<Self, RtspError> {
        let parsed = RtspUrl::parse(url)?;
        Self::connect_with(&parsed)
    }

    /// Connect using an already-parsed URL.
    ///
    /// `rtsps://` URLs are not supported by this entry point on a build
    /// without the `tls` cargo feature; they return
    /// [`RtspError::Tls`] in that case.
    ///
    /// # Errors
    ///
    /// See [`Self::connect`].
    pub fn connect_with(url: &RtspUrl) -> Result<Self, RtspError> {
        let mut client = Self::connect_with_params(url, None, ConnectParams::default())?;
        client.spawn_keepalive_if_needed(None)?;
        Ok(client)
    }

    /// Connect with an optional client-side TLS root-cert store.
    ///
    /// `roots = None` falls back to the platform native trust roots
    /// (loaded via `rustls-native-certs`; the first load that yields a
    /// certificate is kept for the process, an empty one is retried).
    /// `roots = Some(custom)` is used by `RtspClientBuilder::tls_root_certs`
    /// callers that need to trust a self-signed cert (e.g., test fixtures).
    ///
    /// For plain `rtsp://` URLs the roots argument is ignored.
    ///
    /// Uses the default connect/read timeouts and User-Agent, and starts
    /// the keepalive pings. To customize those, use
    /// [`RtspClientBuilder`](crate::RtspClientBuilder).
    ///
    /// # Errors
    ///
    /// See [`Self::connect`].
    pub fn connect_with_roots(
        url: &RtspUrl,
        #[cfg(feature = "tls")] roots: Option<rustls::RootCertStore>,
        #[cfg(not(feature = "tls"))] roots: Option<()>,
    ) -> Result<Self, RtspError> {
        let mut client = Self::connect_with_params(url, roots, ConnectParams::default())?;
        client.spawn_keepalive_if_needed(None)?;
        Ok(client)
    }

    /// Connect with explicit per-connection parameters (timeouts +
    /// User-Agent). Internal: callers use [`Self::connect_with_roots`]
    /// for defaults or [`RtspClientBuilder`](crate::RtspClientBuilder) to
    /// override `params`. Holds the real connect logic that the public
    /// entry points delegate to.
    pub(crate) fn connect_with_params(
        url: &RtspUrl,
        #[cfg(feature = "tls")] roots: Option<rustls::RootCertStore>,
        #[cfg(not(feature = "tls"))] roots: Option<()>,
        params: ConnectParams,
    ) -> Result<Self, RtspError> {
        let _ = &roots; // silence unused on non-tls builds
        let is_tls = matches!(url.scheme(), RtspScheme::Rtsps);
        #[cfg(not(feature = "tls"))]
        if is_tls {
            return Err(RtspError::Tls(
                "TLS support requires the 'tls' cargo feature".into(),
            ));
        }

        let dials_given_addrs = params.connect_to.is_some();
        let addrs = match params.connect_to {
            Some(addrs) => addrs,
            None => (url.host.as_str(), url.port)
                .to_socket_addrs()
                .map_err(|e| RtspError::Io(e.kind()))?
                .collect(),
        };
        // The OS trust store is read before the budget starts (kept for the
        // process once a load yields a certificate), so a slow read cannot
        // use up the handshake's time.
        #[cfg(feature = "tls")]
        if is_tls && roots.is_none() {
            let _ = tls::native_roots();
        }
        // One budget for the TCP connects and the TLS handshake together,
        // starting after name resolution: the addresses share it and the
        // handshake gets what is left.
        // `None` (the budget overflowed `Instant`) means unbounded.
        let deadline = Instant::now().checked_add(params.connect_timeout);
        let (tcp, peer) = dial_in_turn(
            &addrs,
            params.connect_timeout,
            deadline,
            TcpStream::connect_timeout,
        )
        .map_err(|e| RtspError::Io(e.kind()))?;
        tcp.set_read_timeout(Some(params.read_timeout))
            .map_err(|e| RtspError::Io(e.kind()))?;
        tcp.set_write_timeout(Some(CONTROL_WRITE_TIMEOUT))
            .map_err(|e| RtspError::Io(e.kind()))?;
        tcp.set_nodelay(true).ok();
        // An IPv4 address stays one when the socket holds it mapped into
        // IPv6.
        let local_ip = tcp.local_addr().ok().map(|a| a.ip().to_canonical());
        // `?tcp_keepalive=` / `RtspClientBuilder::tcp_keepalive`: applied
        // to the raw TCP socket before any TLS wrap so it covers rtsps://
        // too. Unlike nodelay above this propagates failure — the caller
        // explicitly asked for keepalive, so silently running without it
        // would defeat the dead-peer detection they configured.
        if let Some(idle) = url.tcp_keepalive {
            let ka = socket2::TcpKeepalive::new().with_time(idle);
            socket2::SockRef::from(&tcp)
                .set_tcp_keepalive(&ka)
                .map_err(|e| RtspError::Io(e.kind()))?;
        }
        // `RtspClientBuilder::sndbuf`: on the raw socket before any TLS wrap,
        // so rtsps:// gets it too; a refused size propagates like keepalive.
        set_socket_buffers(&tcp, None, params.sndbuf).map_err(|e| RtspError::Io(e.kind()))?;
        #[cfg(test)]
        if let Some(probe) = &params.socket_probe {
            let _ = probe.send(tcp.try_clone().map_err(|e| RtspError::Io(e.kind()))?);
        }

        let stream = if is_tls {
            #[cfg(feature = "tls")]
            {
                stream::Stream::from_tls(tls::TlsStream::connect(
                    url,
                    tcp,
                    roots,
                    params.read_timeout,
                    deadline,
                )?)
            }
            #[cfg(not(feature = "tls"))]
            {
                // Unreachable: the early-return above already short-
                // circuited. Kept as a compile-time guard.
                unreachable!("tls feature disabled but rtsps:// reached connect path")
            }
        } else {
            stream::Stream::from_plain(tcp)
        }
        .map_err(|e| RtspError::Io(e.kind()))?;

        // A user name without a password answers a challenge with an empty
        // one (RFC 7617 allows it), so `u@h` and `u:@h` behave the same.
        let credentials = url
            .username
            .as_ref()
            .filter(|username| !username.is_empty())
            .map(|username| Credentials {
                username: username.clone(),
                password: url
                    .password
                    .clone()
                    .unwrap_or_else(|| SecretString::new("".into())),
            });
        let engine = ClientEngine::new(EngineConfig {
            uri: url.render_no_credentials(),
            version: url.rtsp_version,
            user_agent: params.user_agent,
            credentials,
            schemes: params.auth_schemes,
        });
        let cancel = FlagCancel::new();
        let life = life::SessionLife::default();
        let later_life = life::LaterLife::default();
        let frames_dropped_inbound = Arc::new(AtomicU64::new(0));
        let undelivered = Arc::<AtomicU64>::default();
        let play_generation = Arc::<AtomicU64>::default();
        let shared = driver::Shared {
            cancel: cancel.clone(),
            life: life.clone(),
            later: later_life.clone(),
            media_dropped: Arc::new(AtomicU64::new(0)),
            frames_dropped_inbound: frames_dropped_inbound.clone(),
            undelivered: undelivered.clone(),
            play_generation: play_generation.clone(),
            #[cfg(test)]
            exit_gate: params.exit_gate,
            #[cfg(test)]
            drop_gate: params.drop_gate,
            #[cfg(test)]
            done_gate: params.done_gate,
            #[cfg(test)]
            pass_gate: Default::default(),
            #[cfg(test)]
            cnonces_drawn: Default::default(),
        };
        let tail_rule = driver::TailRule {
            bound: params.undelivered_timeout,
            places: driver::TailPlaces::default(),
        };
        #[cfg(test)]
        let tail_rule = driver::TailRule {
            places: params.tail_places.unwrap_or_default(),
            ..tail_rule
        };
        #[cfg(test)]
        let driver = match params.write_stall {
            Some(stall) => driver::spawn_with(stream, engine, shared, stall, tail_rule),
            None => driver::spawn(stream, engine, shared, tail_rule),
        };
        #[cfg(not(test))]
        let driver = driver::spawn(stream, engine, shared, tail_rule);
        let driver = driver.map_err(|e| RtspError::Io(e.kind()))?;

        Ok(Self {
            url: url.clone(),
            session_id: None,
            controls: control_url::Controls::default(),
            cancel,
            request_timeout: params.request_timeout,
            life,
            later_life,
            driver,
            local_ip,
            peer_ip: peer.ip().to_canonical(),
            dials_given_addrs,
            media_source: params.media_source,
            udp_port_range: params.udp_port_range,
            play_seqs: PlaySeqs::default(),
            pull_routes: setup::PullRoutes::default(),
            multicast_groups: setup::GroupMemberships::default(),
            frames_dropped_inbound,
            undelivered,
            play_generation,
            push: None,
        })
    }

    /// Get a clone-able cancel handle.
    pub fn cancel_handle(&self) -> RtspCancelHandle {
        self.cancel.clone()
    }

    /// Start the keepalive pings on the client's thread, or retune them.
    ///
    /// `override_interval` lets callers force a specific cadence
    /// (typically supplied by `RtspClientBuilder::keepalive_interval`);
    /// when `None`, the cadence starts at half the session timeout (60 s
    /// until SETUP learns one) and is retuned when SETUP learns the
    /// server-advertised timeout.
    ///
    /// On a client that already pings (every client but one built with
    /// `RtspClientBuilder::no_auto_keepalive(true)`), a call with an
    /// interval retunes the pings to it and holds it against the timeout a
    /// SETUP learns; a call with `None` changes nothing. Pings that ended
    /// with their session (a TEARDOWN, an expiry) are not started again by
    /// this call: the client's next session starts its own, at the cadence
    /// asked for last. A cancel ends them for good.
    //
    // Exposed `#[doc(hidden)] pub` so the integration test in
    // `tests/rtsp_client/keepalive.rs` can drive it without going
    // through `RtspClientBuilder`. The builder and the bare connect entry
    // points also call this.
    ///
    /// # Errors
    ///
    /// Returns [`RtspError::Io`] if the client's thread has ended or its
    /// command queue is full.
    #[doc(hidden)]
    pub fn spawn_keepalive_if_needed(
        &mut self,
        override_interval: Option<Duration>,
    ) -> Result<(), RtspError> {
        self.driver
            .send(Command::EnableKeepalive(override_interval))
    }

    /// Returns false once the session is known dead: the control
    /// connection ended (the peer closed or reset it, a write made no
    /// progress, or the peer broke the message framing), a keepalive
    /// ping was answered `454 Session Not Found` or could not be encoded,
    /// or the server ended the session with its teardown notice or a
    /// `REDIRECT`; also false once the client's thread has ended. Returns
    /// true until then, and again once a SETUP has started a new session
    /// on a connection that is still open.
    pub fn is_session_alive(&self) -> bool {
        !self.current_life().is_dead()
    }

    /// The life of the session the client holds now, or held last: the
    /// first one's until the client's thread has started a later session.
    pub(crate) fn current_life(&self) -> life::SessionLife {
        self.later_life.get().unwrap_or_else(|| self.life.clone())
    }

    /// End the session and the client. When a session is open, send
    /// TEARDOWN with one 500 ms bound over writing it and its reply
    /// ([`Self::teardown_within`]); then stop the client's thread and wait
    /// up to 2 s for it to end. When it returns, the thread has closed the
    /// control connection, unless the 2 s ran out or the server has not
    /// acknowledged everything (below): the thread is then left to end on
    /// its own.
    ///
    /// This does not set the cancel flag while it waits, so the reply is
    /// awaited; the `Drop` that runs as `close` returns sets it, so a cancel
    /// handle the caller kept reads cancelled afterwards. On a client whose
    /// cancel is already set, the TEARDOWN is still written, its reply is
    /// not awaited and the result is [`RtspError::LocalCancel`].
    ///
    /// The end reason it leaves (unless one was recorded before: first
    /// writer wins) is `CleanTeardown` when the server accepts the TEARDOWN
    /// (`2xx` or `454`) on a client whose cancel was not set; `Cancelled`
    /// when it refuses or does not answer it, or when the client's cancel
    /// was set before the TEARDOWN: that `Cancelled` is recorded before the
    /// TEARDOWN is written, so the server's answer cannot replace it.
    ///
    /// The connection is closed in order, to a server that reads and to one
    /// that has stopped reading alike; the client's own 5 s write stall
    /// resets it. On Linux and Android the thread follows a connection whose
    /// server has not acknowledged everything after `close` has returned, and
    /// resets it when
    /// [`RtspClientBuilder::undelivered_timeout`](crate::RtspClientBuilder::undelivered_timeout)
    /// (10 s by default) has passed since its end; elsewhere the system keeps
    /// what it holds, at most the send buffer it grants
    /// ([`RtspClientBuilder::sndbuf`](crate::RtspClientBuilder::sndbuf)).
    ///
    /// Dropping the client instead sets the cancel, writes TEARDOWN within
    /// the same 500 ms bound when a session is open, and tells the thread
    /// to stop without waiting for it. It records `Cancelled` before the
    /// TEARDOWN unless a reason was recorded before.
    ///
    /// # Errors
    ///
    /// The TEARDOWN's result, as [`Self::teardown_within`] reports it, so
    /// a TEARDOWN the server refuses is [`RtspError::Protocol`] with its
    /// status; `Ok(())` when no session is open. The thread is stopped on
    /// every outcome.
    pub fn close(self) -> Result<(), RtspError> {
        self.close_with(CLOSE_JOIN_BOUND)
    }

    /// [`Self::close`] with `join_bound` as the wait for the thread.
    fn close_with(mut self, join_bound: Duration) -> Result<(), RtspError> {
        self.end_within(join_bound)
        // `Drop` runs next with the session already cleared: it writes no
        // second TEARDOWN.
    }

    /// What [`Self::close`] does, on a client its caller still holds: the
    /// TEARDOWN, then the stop of the thread and the wait for it. The
    /// client's drop, which sets the cancel, is left to the caller.
    pub(crate) fn end_within(&mut self, join_bound: Duration) -> Result<(), RtspError> {
        let r = self.teardown_within(CLOSE_TEARDOWN_BOUND);
        self.driver.stop();
        let _ = self.driver.join_within(join_bound);
        r
    }
}

impl Drop for RtspClient {
    // Drop does not join: the thread, told to stop, closes the socket and
    // ends on its own. `close` is the call that waits for it.
    fn drop(&mut self) {
        // The cancel first: with it set, the TEARDOWN below waits only for
        // its bytes to reach the kernel, not for the reply.
        self.cancel.cancel();
        // The reason before the TEARDOWN, so nothing the server does after
        // the drop (an answer, a close, garbage, a reset) can replace it.
        self.current_life().record(EndReason::Cancelled);
        if self.session_id.is_some() {
            let _ = self.teardown_within(CLOSE_TEARDOWN_BOUND);
        }
        self.driver.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::builder::RtspClientBuilder;
    use super::*;
    use std::net::TcpListener;

    use tst_test_helpers::timing::scaled;

    /// Three addresses for a walk whose dials are scripted.
    fn walk_addrs() -> [SocketAddr; 3] {
        ["192.0.2.1:554", "192.0.2.2:554", "192.0.2.3:554"].map(|a| a.parse().unwrap())
    }

    /// The part of `budget` each dial was handed, when every dial fails at
    /// once.
    fn shares_of_failing_dials(addrs: &[SocketAddr], budget: Duration) -> Vec<Duration> {
        let mut shares = Vec::new();
        let r = dial_in_turn(
            addrs,
            budget,
            Instant::now().checked_add(budget),
            |_, share| -> std::io::Result<()> {
                shares.push(share);
                Err(std::io::ErrorKind::ConnectionRefused.into())
            },
        );
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::ConnectionRefused);
        shares
    }

    /// Each address is handed what is left of the one budget over the
    /// addresses left: a first that fails at once leaves the second the
    /// rest, not the half it was handed itself.
    #[test]
    fn addresses_dialled_in_turn_share_one_budget() {
        let budget = Duration::from_secs(1000);
        let shares = shares_of_failing_dials(&walk_addrs()[..2], budget);
        assert_eq!(shares.len(), 2);
        assert_eq!(shares[0], budget / 2);
        assert!(
            shares[1] > budget * 9 / 10 && shares[1] < budget,
            "{:?}",
            shares[1]
        );
    }

    /// One address is handed the whole budget, as before there was a walk.
    #[test]
    fn a_single_address_is_handed_the_whole_budget() {
        let budget = Duration::from_secs(10);
        assert_eq!(
            shares_of_failing_dials(&walk_addrs()[..1], budget),
            [budget]
        );
    }

    /// The first address is dialled whatever its part is; a later one whose
    /// part is under a millisecond is not, and the first's error is the
    /// walk's.
    #[test]
    fn a_later_address_with_under_a_millisecond_is_not_dialled() {
        let shares = shares_of_failing_dials(&walk_addrs(), Duration::from_micros(900));
        assert_eq!(shares, [Duration::from_micros(300)]);
    }

    /// When no address connects the error is the last one's.
    #[test]
    fn a_walk_that_connects_nowhere_reports_the_last_error() {
        let addrs = walk_addrs();
        let r = dial_in_turn(&addrs, Duration::from_secs(1000), None, |addr, _| {
            Err::<(), _>(std::io::Error::from(if *addr == addrs[2] {
                std::io::ErrorKind::HostUnreachable
            } else {
                std::io::ErrorKind::ConnectionRefused
            }))
        });
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::HostUnreachable);
    }

    /// The walk stops at the first address that connects and names it.
    #[test]
    fn the_first_address_that_connects_ends_the_walk() {
        let addrs = walk_addrs();
        let budget = Duration::from_secs(1000);
        let mut dialled = Vec::new();
        let (at, peer) = dial_in_turn(&addrs, budget, None, |addr, _| {
            dialled.push(*addr);
            if *addr == addrs[1] {
                Ok(dialled.len())
            } else {
                Err(std::io::ErrorKind::ConnectionRefused.into())
            }
        })
        .unwrap();
        assert_eq!((at, peer), (2, addrs[1]));
        assert_eq!(dialled, addrs[..2]);
    }

    #[test]
    fn connect_to_loopback_listener_succeeds() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accept in background so connect_with doesn't hang.
        std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let url = format!("rtsp://127.0.0.1:{}/test", port);
        let c = RtspClient::connect(&url).unwrap();
        assert!(matches!(c.url.scheme(), RtspScheme::Rtsp));
    }

    /// `?tcp_keepalive=` must actually reach the OS: SO_KEEPALIVE reads
    /// back enabled on the connected control socket, and stays at the OS
    /// default (off) when the knob is absent.
    #[test]
    fn tcp_keepalive_query_applies_to_control_socket() {
        let keepalive_state = |query: &str| -> bool {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let _ = listener.accept();
            });
            let url = RtspUrl::parse(&format!("rtsp://127.0.0.1:{port}/test{query}")).unwrap();
            let (probe, socket) = std::sync::mpsc::channel();
            let _c = RtspClient::connect_with_params(
                &url,
                None,
                ConnectParams {
                    socket_probe: Some(probe),
                    ..Default::default()
                },
            )
            .unwrap();
            let socket = socket.recv().unwrap();
            socket2::SockRef::from(&socket).keepalive().unwrap()
        };
        assert!(
            keepalive_state("?tcp_keepalive=30"),
            "knob set -> SO_KEEPALIVE enabled"
        );
        assert!(
            !keepalive_state(""),
            "knob absent -> SO_KEEPALIVE stays off"
        );
    }

    /// What the kernel reports for `SO_SNDBUF` on a fresh TCP socket before
    /// and after a request for `bytes`. Kernels differ (Linux doubles the
    /// request and clamps it; macOS and Windows store it as given), so the
    /// client's socket is compared against a control socket that got the
    /// same request, never against a fixed number.
    fn control_sndbuf(bytes: usize) -> (usize, usize) {
        let c = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let default = c.send_buffer_size().unwrap();
        c.set_send_buffer_size(bytes).unwrap();
        (default, c.send_buffer_size().unwrap())
    }

    /// The control socket's `SO_SNDBUF` of a client built with `build`
    /// against a loopback listener that only accepts.
    fn connected_sndbuf(build: impl FnOnce(RtspClientBuilder) -> RtspClientBuilder) -> usize {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || listener.accept().map(|(s, _)| s));
        let (tx, rx) = std::sync::mpsc::channel();
        let builder = RtspClientBuilder::new(&format!("rtsp://127.0.0.1:{port}/test")).unwrap();
        let _client = build(builder.socket_probe(tx)).connect().unwrap();
        let socket = rx.recv().unwrap();
        let _ = peer.join();
        socket2::SockRef::from(&socket).send_buffer_size().unwrap()
    }

    #[test]
    fn sndbuf_sizes_the_control_socket() {
        let (default, expected) = control_sndbuf(64 * 1024);
        assert_ne!(
            default, expected,
            "a 64 KiB request must be distinguishable from the default on this host"
        );
        let got = connected_sndbuf(|b| b.sndbuf(64 * 1024));
        assert_eq!(got, expected, "SO_SNDBUF not applied from sndbuf()");
    }

    #[test]
    fn an_unset_sndbuf_leaves_the_control_socket_alone() {
        let (_, sized) = control_sndbuf(64 * 1024);
        let got = connected_sndbuf(|b| b);
        assert_eq!(
            got,
            connected_sndbuf(|b| b),
            "two untouched connections must read the same buffer"
        );
        assert_ne!(got, sized, "an unset sndbuf must not size the socket");
    }

    #[test]
    #[cfg(feature = "tls")]
    fn sndbuf_is_applied_before_the_tls_handshake() {
        use crate::rtsp::client::tls::test_peer::tls_test_peer;
        let (_, expected) = control_sndbuf(64 * 1024);
        let (port, roots, peer) = tls_test_peer(drop, |_| {});
        let (tx, rx) = std::sync::mpsc::channel();
        let _client = RtspClientBuilder::new(&format!("rtsps://127.0.0.1:{port}/test"))
            .unwrap()
            .tls_root_certs(roots)
            .sndbuf(64 * 1024)
            .socket_probe(tx)
            .connect()
            .unwrap();
        let socket = rx.recv().unwrap();
        peer.join().unwrap();
        let got = socket2::SockRef::from(&socket).send_buffer_size().unwrap();
        assert_eq!(got, expected, "SO_SNDBUF not applied before the handshake");
    }

    #[test]
    fn undelivered_timeout_outside_its_range_is_refused_before_any_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("rtsp://127.0.0.1:{port}/test");
        let connect = |t| {
            RtspClientBuilder::new(&url)
                .unwrap()
                .undelivered_timeout(t)
                .connect_timeout(Duration::from_millis(200))
                .request_timeout(Some(Duration::from_millis(200)))
                .connect()
                .err()
        };
        let refused = |e: &Option<RtspError>| {
            matches!(e, Some(RtspError::Io(std::io::ErrorKind::InvalidInput)))
        };
        for bad in [
            Duration::ZERO,
            Duration::from_millis(999),
            Duration::from_millis(60_001),
            Duration::MAX,
        ] {
            let e = connect(bad);
            assert!(refused(&e), "{bad:?}: {e:?}");
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a refused timeout must not open a connection"
        );
        for good in [Duration::from_secs(1), Duration::from_secs(60)] {
            let e = connect(good);
            assert!(!refused(&e), "{good:?}: {e:?}");
        }
    }

    #[test]
    fn an_out_of_range_sndbuf_is_refused_before_any_socket() {
        use tst_core::url::common::MAX_BYTE_SIZE;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = format!("rtsp://127.0.0.1:{port}/test");
        for bad in [0, MAX_BYTE_SIZE + 1] {
            let e = RtspClientBuilder::new(&url)
                .unwrap()
                .sndbuf(bad)
                .connect()
                .err();
            assert!(
                matches!(e, Some(RtspError::Io(std::io::ErrorKind::InvalidInput))),
                "sndbuf({bad}): {e:?}"
            );
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "a refused size must not open a connection"
        );
        // The largest size passes the check; the kernel may clamp it or
        // refuse it, but not as an invalid argument of ours.
        let e = RtspClientBuilder::new(&url)
            .unwrap()
            .sndbuf(MAX_BYTE_SIZE)
            .connect()
            .err();
        assert!(
            !matches!(e, Some(RtspError::Io(std::io::ErrorKind::InvalidInput))),
            "sndbuf(MAX_BYTE_SIZE) must pass the range check: {e:?}"
        );
    }

    #[test]
    #[cfg(not(feature = "tls"))]
    fn rtsps_without_tls_feature_errors() {
        let e = RtspClient::connect("rtsps://localhost:322/test").unwrap_err();
        assert!(matches!(e, RtspError::Tls(_)));
    }

    /// A hostile-but-parseable `Session: timeout=` near `u64::MAX`
    /// seconds must saturate, not wrap through `as u64` into a tiny
    /// cadence (a hot ping loop).
    #[test]
    fn duration_ms_saturates_instead_of_truncating() {
        assert_eq!(
            duration_ms_saturating(Duration::from_secs(u64::MAX)),
            u64::MAX
        );
        assert_eq!(duration_ms_saturating(Duration::from_secs(30)), 30_000);
    }

    /// A peer for one client that reports each `OPTIONS` it reads and holds
    /// the connection until the client hangs up.
    fn peer_reporting_pings() -> (
        String,
        std::sync::mpsc::Receiver<()>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Read;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut reported = 0;
            let mut buf = [0u8; 1024];
            loop {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
                let pings = String::from_utf8_lossy(&seen).matches("OPTIONS ").count();
                for _ in reported..pings {
                    let _ = seen_tx.send(());
                }
                reported = pings;
            }
        });
        (format!("rtsp://127.0.0.1:{port}/test"), seen_rx, peer)
    }

    /// A later call with an interval retunes the running pinger: after one
    /// that pinned ten minutes, the pings come at the second call's 20 ms.
    #[test]
    fn spawn_keepalive_with_an_interval_retunes_a_running_pinger() {
        let (url, seen, peer) = peer_reporting_pings();
        let mut c = RtspClient::connect(&url).unwrap();
        c.spawn_keepalive_if_needed(Some(Duration::from_secs(600)))
            .unwrap();
        c.spawn_keepalive_if_needed(Some(Duration::from_millis(20)))
            .unwrap();
        seen.recv_timeout(scaled(Duration::from_secs(2)))
            .expect("a ping at the second call's 20 ms interval");
        drop(c);
        peer.join().unwrap();
    }

    /// A later call without an interval leaves the cadence the caller
    /// pinned: the pings keep coming at 20 ms, not at the derived 30 s.
    #[test]
    fn spawn_keepalive_without_an_interval_on_a_running_pinger_does_nothing() {
        let (url, seen, peer) = peer_reporting_pings();
        let mut c = RtspClient::connect(&url).unwrap();
        c.spawn_keepalive_if_needed(Some(Duration::from_millis(20)))
            .unwrap();
        c.spawn_keepalive_if_needed(None).unwrap();
        for nth in 1..=3 {
            seen.recv_timeout(scaled(Duration::from_secs(2)))
                .unwrap_or_else(|_| panic!("ping {nth} at the 20 ms interval"));
        }
        drop(c);
        peer.join().unwrap();
    }

    #[test]
    fn cancel_handle_toggles_flag() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let url = format!("rtsp://127.0.0.1:{}/test", port);
        let c = RtspClient::connect(&url).unwrap();
        let h = c.cancel_handle();
        assert!(!h.is_cancelled());
        h.cancel();
        assert!(h.is_cancelled());
    }

    /// Fake peer: accepts one TCP connection, holds it open briefly, never
    /// replies, then closes.
    fn client_against_silent_peer() -> RtspClient {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(200));
            drop(sock);
        });
        RtspClient::connect(&format!("rtsp://{addr}/s")).unwrap()
    }

    /// Ends the client's thread.
    fn end_the_driver(client: &mut RtspClient) {
        client.driver.stop();
        assert!(
            client.driver.join_within(scaled(Duration::from_secs(5))),
            "the client's thread did not end"
        );
    }

    /// `Drop` runs its TEARDOWN path against a thread that has already
    /// ended, and neither panics nor waits out its bounds.
    #[test]
    fn drop_does_not_panic_when_the_driver_has_ended() {
        let mut client = client_against_silent_peer();
        // Make Drop take the TEARDOWN path.
        client.session_id = Some("12345".into());
        end_the_driver(&mut client);
        let t0 = Instant::now();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(client)));
        assert!(r.is_ok(), "Drop panicked with the client's thread ended");
        assert!(
            t0.elapsed() < scaled(Duration::from_millis(400)),
            "Drop took {:?}",
            t0.elapsed()
        );
    }

    /// `Drop` does not wait for the client's thread: it returns while the
    /// thread is held after its loop with the socket still open, and once
    /// released the thread ends on its own and the peer reads the end.
    #[test]
    fn drop_does_not_wait_for_the_thread() {
        use std::io::Read;
        use std::sync::mpsc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Bounds a client that never hangs up; not reached by a
            // passing test.
            sock.set_read_timeout(Some(Duration::from_secs(30))).ok();
            let _ = sock.read_to_end(&mut Vec::new());
        });
        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let url = RtspUrl::parse(&format!("rtsp://127.0.0.1:{port}/test")).unwrap();
        let client = RtspClient::connect_with_params(
            &url,
            None,
            ConnectParams {
                exit_gate: Some((held_tx, release_rx)),
                ..Default::default()
            },
        )
        .unwrap();

        let t0 = Instant::now();
        drop(client);
        let elapsed = t0.elapsed();
        held.recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the client's thread left its loop");
        // Unscaled on purpose: `Drop` does microseconds of work, and a join
        // would take the whole `CLOSE_JOIN_BOUND` with the thread held.
        assert!(
            elapsed < CLOSE_JOIN_BOUND,
            "Drop waited {elapsed:?} for the client's thread"
        );
        assert!(
            !peer.is_finished(),
            "the held thread closed its socket before it was released"
        );

        release.send(()).unwrap();
        let deadline = Instant::now() + scaled(Duration::from_secs(1));
        while !peer.is_finished() {
            assert!(
                Instant::now() < deadline,
                "the released thread did not close its socket"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        peer.join().unwrap();
    }

    /// A client and a peer that reads until the connection ends, with the
    /// client's thread held after its loop until `release` is sent (when
    /// `gate` is set).
    fn gated_client(
        gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    ) -> (RtspClient, std::thread::JoinHandle<()>) {
        use std::io::Read;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Bounds a client that never hangs up; not reached by a
            // passing test.
            sock.set_read_timeout(Some(Duration::from_secs(30))).ok();
            let _ = sock.read_to_end(&mut Vec::new());
        });
        let url = RtspUrl::parse(&format!("rtsp://127.0.0.1:{port}/test")).unwrap();
        let client = RtspClient::connect_with_params(
            &url,
            None,
            ConnectParams {
                exit_gate: gate,
                ..Default::default()
            },
        )
        .unwrap();
        (client, peer)
    }

    /// On a client without a session `Drop` records the cancel itself: no
    /// TEARDOWN runs, and the client's thread, held before it records its
    /// own end, has recorded nothing when the slot is read.
    #[test]
    fn drop_records_the_cancel_on_a_client_without_a_session() {
        use std::sync::mpsc;

        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (client, peer) = gated_client(Some((held_tx, release_rx)));
        assert!(client.session_id.is_none());
        let end_reason = client.life.end_reason.clone();

        drop(client);
        assert_eq!(end_reason.get(), Some(EndReason::Cancelled));

        held.recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the client's thread left its loop");
        release.send(()).unwrap();
        peer.join().unwrap();
    }

    /// `close` waits for the client's thread: when it returns, the thread
    /// has ended (its copy of the shared state is gone), and it did not
    /// need the whole join bound to see that.
    #[test]
    fn close_returns_after_the_thread_has_ended() {
        assert_eq!(CLOSE_JOIN_BOUND, Duration::from_secs(2));
        let (client, peer) = gated_client(None);
        let session_dead = client.life.session_dead.clone();

        let t0 = Instant::now();
        let r = client.close();
        let elapsed = t0.elapsed();

        assert!(r.is_ok(), "got {r:?}");
        assert_eq!(
            Arc::strong_count(&session_dead),
            1,
            "the client's thread still runs after close returned"
        );
        assert!(
            elapsed < CLOSE_JOIN_BOUND,
            "close took {elapsed:?}: the thread did not end at once"
        );
        peer.join().unwrap();
    }

    /// A pull client writes requests only, and its server has taken them
    /// all: `close()` closes the connection in order at once. With no place
    /// for an ended connection, one that was followed would be reset.
    #[test]
    fn a_pull_client_with_nothing_held_closes_at_once() {
        use std::io::{Read, Write};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(30))).ok();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            sock.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n")
                .unwrap();
            sock.read(&mut byte)
        });
        let mut builder = RtspClientBuilder::new(&format!("rtsp://127.0.0.1:{port}/live"))
            .unwrap()
            .no_auto_keepalive(true);
        builder.tail_places = Some(driver::TailPlaces {
            taken: Arc::default(),
            limit: 0,
        });
        let mut client = builder.connect().unwrap();
        client.options().unwrap();
        let undelivered = client.undelivered.clone();
        client.close().unwrap();
        let end = server.join().unwrap();
        assert!(matches!(end, Ok(0)), "{end:?}");
        assert_eq!(undelivered.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// A thread that does not end within the join bound: `close` waits the
    /// whole bound, returns with the thread still running, and the thread
    /// ends on its own once it can (the peer then reads the end).
    #[test]
    fn close_leaves_a_thread_that_outlives_its_bound_to_finish() {
        use std::sync::mpsc;

        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (client, peer) = gated_client(Some((held_tx, release_rx)));
        let session_dead = client.life.session_dead.clone();
        let bound = Duration::from_millis(300);

        let t0 = Instant::now();
        let r = client.close_with(bound);
        let elapsed = t0.elapsed();

        assert!(r.is_ok(), "got {r:?}");
        assert!(
            elapsed >= bound,
            "close returned in {elapsed:?}, before its bound"
        );
        held.recv_timeout(scaled(Duration::from_secs(5)))
            .expect("the client's thread left its loop");
        assert_eq!(
            Arc::strong_count(&session_dead),
            2,
            "the held thread ended before it was released"
        );
        assert!(!peer.is_finished(), "the held thread closed its socket");

        release.send(()).unwrap();
        let deadline = Instant::now() + scaled(Duration::from_secs(1));
        while !peer.is_finished() {
            assert!(
                Instant::now() < deadline,
                "the released thread did not close its socket"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        peer.join().unwrap();
    }

    /// A request when the client's thread has ended is `Io(UnexpectedEof)`
    /// at once, and the session is still cleared.
    #[test]
    fn a_request_when_the_driver_has_ended_is_io() {
        let mut client = client_against_silent_peer();
        client.session_id = Some("12345".into());
        end_the_driver(&mut client);
        let deadline = Instant::now() + Duration::from_millis(300);
        let r = client.teardown_with_deadline(Some(deadline), None);
        assert!(
            matches!(r, Err(RtspError::Io(std::io::ErrorKind::UnexpectedEof))),
            "got {r:?}"
        );
        assert!(client.session_id.is_none());
    }
}
