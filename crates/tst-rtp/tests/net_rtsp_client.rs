//! Domain harness: RTSP client: SETUP/PLAY/TEARDOWN, auth, fallback, TLS, keepalive, interleaved
//! (consolidated from the former per-file tests/*.rs — see tests/MOVEMENT_MAP.md).
//!
//! Each `mod` below is one former top-level integration-test file, now
//! compiled into this single binary. Test bodies are unchanged; only the
//! module path gained a `rtsp_client::<file>::` prefix.

// Shared fixtures (loopback RTSP server, self-signed TLS certs), declared
// once at the binary root so `crate::fixtures::*` resolves for every member.
#[path = "fixtures/mod.rs"]
mod fixtures;
#[path = "rtsp_client/auth.rs"]
mod auth;
#[path = "rtsp_client/builder_timeouts.rs"]
mod builder_timeouts;
#[path = "rtsp_client/clean_teardown_demux.rs"]
mod clean_teardown_demux;
#[path = "rtsp_client/connect_to.rs"]
mod connect_to;
#[path = "rtsp_client/control_url.rs"]
mod control_url;
#[path = "rtsp_client/default_transport.rs"]
mod default_transport;
#[path = "rtsp_client/fallback.rs"]
mod fallback;
// Gate lives inside the file itself (`#![cfg(feature = "rtsp-server")]`) —
// it drives a real in-process `tst_rtp::RtspServer` as its peer (not the
// hand-rolled `fixtures::rtsp_loopback_server`).
#[path = "rtsp_client/interleaved_e2e.rs"]
mod interleaved_e2e;
#[path = "rtsp_client/interleaved_rtcp.rs"]
mod interleaved_rtcp;
#[path = "rtsp_client/keepalive.rs"]
mod keepalive;
#[path = "rtsp_client/keepalive_overflow.rs"]
mod keepalive_overflow;
#[path = "rtsp_client/keepalive_retune.rs"]
mod keepalive_retune;
#[path = "rtsp_client/pause_play_ssrc.rs"]
mod pause_play_ssrc;
#[path = "rtsp_client/recv_timeout.rs"]
mod recv_timeout;
#[path = "rtsp_client/request_failures.rs"]
mod request_failures;
#[path = "rtsp_client/setup_play.rs"]
mod setup_play;
#[cfg(unix)]
#[path = "fixtures/signal.rs"]
mod signal;
#[cfg(unix)]
#[path = "rtsp_client/signal_interrupt.rs"]
mod signal_interrupt;
#[path = "rtsp_client/stream_end_reason.rs"]
mod stream_end_reason;
#[path = "rtsp_client/teardown.rs"]
mod teardown;
// Gate lives inside the file itself (`#![cfg(feature = "rtsp-server-tls")]`)
// — it drives a real in-process `rtsps://` server via `RtspServerBuilder`.
#[path = "rtsp_client/tls_keepalive.rs"]
mod tls_keepalive;
// Gate lives inside the file itself (`#![cfg(feature = "tls")]`) — it drives
// the client's rustls handshake against hand-rolled TLS peers.
#[path = "rtsp_client/tls_handshake.rs"]
mod tls_handshake;
#[path = "rtsp_client/setup_reply.rs"]
mod setup_reply;
#[path = "rtsp_client/udp_session.rs"]
mod udp_session;
#[path = "rtsp_client/loopback_fixture.rs"]
mod loopback_fixture;
#[path = "rtsp_client/two_media_interleaved.rs"]
mod two_media_interleaved;
#[path = "rtsp_client/multicast_pull.rs"]
mod multicast_pull;
#[path = "rtsp_client/udp_rtcp.rs"]
mod udp_rtcp;
#[path = "rtsp_client/server_requests.rs"]
mod server_requests;
