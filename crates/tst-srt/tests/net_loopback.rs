//! Domain harness: SRT end-to-end loopback transfer, handshake, encryption, and timeouts
//! (consolidated from the former per-file tests/*.rs — see tests/MOVEMENT_MAP.md).
//!
//! Each `mod` below is one former top-level integration-test file, now
//! compiled into this single binary. Test bodies are unchanged; only the
//! module path gained a `loopback::<file>::` prefix.

// Shared loopback helpers + the `require_loopback!` macro, declared once at
// the binary root so `crate::common::*` and the macro resolve for every member.
#[macro_use]
#[path = "common/mod.rs"]
mod common;
#[path = "loopback/accept_handle.rs"]
mod accept_handle;
#[path = "loopback/cancellation_loopback.rs"]
mod cancellation_loopback;
#[path = "loopback/connect_timeout.rs"]
mod connect_timeout;
#[path = "loopback/dial_nonblocking.rs"]
mod dial_nonblocking;
#[path = "loopback/encrypted_packet_filter.rs"]
mod encrypted_packet_filter;
#[path = "loopback/exit_with_parked_call.rs"]
mod exit_with_parked_call;
#[path = "loopback/getaddrinfo_walk.rs"]
mod getaddrinfo_walk;
#[path = "loopback/handshake.rs"]
mod handshake;
#[path = "loopback/ipv6_loopback.rs"]
mod ipv6_loopback;
#[path = "loopback/key_length_negotiation.rs"]
mod key_length_negotiation;
#[path = "loopback/listen_rules.rs"]
mod listen_rules;
#[path = "loopback/listen_rules_decider.rs"]
mod listen_rules_decider;
#[path = "loopback/listen_rules_encrypted.rs"]
mod listen_rules_encrypted;
#[path = "loopback/listen_rules_reentry.rs"]
mod listen_rules_reentry;
#[path = "loopback/listen_rules_wire.rs"]
mod listen_rules_wire;
#[path = "loopback/listener_accept_one_cancellable.rs"]
mod listener_accept_one_cancellable;
#[path = "loopback/listener_accept_timeout.rs"]
mod listener_accept_timeout;
#[path = "loopback/listener_cancel.rs"]
mod listener_cancel;
#[path = "loopback/maxbw_roundtrip.rs"]
mod maxbw_roundtrip;
#[path = "loopback/payload_limit.rs"]
mod payload_limit;
#[path = "loopback/peer_eof_is_not_a_cancel.rs"]
mod peer_eof_is_not_a_cancel;
#[path = "loopback/peer_idle_timeout.rs"]
mod peer_idle_timeout;
#[path = "loopback/reaped_socket.rs"]
mod reaped_socket;
#[path = "loopback/socket_state.rs"]
mod socket_state;
#[path = "loopback/srto_sender.rs"]
mod srto_sender;
#[path = "loopback/url_open.rs"]
mod url_open;
