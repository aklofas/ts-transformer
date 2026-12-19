//! Configuration structs — the canonical types for socket/listener setup.
//!
//! `SrtSocketBuilder`/`SrtListenerBuilder` (in `builder.rs`) are sugar over these.
//! Bindings (UniFFI dictionaries, JNI POJOs, cbindgen C structs) consume
//! these directly.

use crate::error::OptionError;
use crate::options::{
    Congestion, KeyLength, MaxBandwidth, PacketFilter, Passphrase, Role, StreamId,
};
use std::time::Duration;

/// Sender-pipeline default for `SRTO_CONNTIMEO`. libsrt's default is 3s,
/// which is too short for the radio-link domain this library targets
/// (LOS-over-terrain interruptions, antenna repointing, radio warm-up).
const SENDER_DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Sender-pipeline default for `SRTO_LINGER`. libsrt's live-mode default is
/// off (`l_onoff=0` — close does not wait, and data still queued in the
/// send buffer is dropped). 5s is long enough to drain a
/// small backlog under healthy conditions, short enough to never stall a
/// `ManagedTransport` reconnect cycle noticeably.
const SENDER_DEFAULT_LINGER: Duration = Duration::from_secs(5);

/// Receiver-pipeline default for `SRTO_CONNTIMEO`. Caller-mode receivers
/// face the same radio-link rendezvous reality as senders.
const RECEIVER_DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Configuration for a caller-side data socket.
///
/// All `Option<T>` fields default to `None`, meaning "leave the libsrt default."
/// An explicit `key_length` is applied even without a `passphrase`.
#[must_use]
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct SrtSocketConfig {
    // Encryption
    pub passphrase: Option<Passphrase>,
    /// AES key length; `None` lets libsrt negotiate: it adopts the peer's
    /// advertised length, and AES-128 when neither side sets one.
    pub key_length: Option<KeyLength>,

    // Timeouts
    pub send_timeout: Option<Duration>,
    /// `SRTO_RCVTIMEO`: how long a receive waits for a message before it
    /// reports a timeout; `None` waits without one. With the vendored
    /// libsrt no message is handed out before its play time (one latency
    /// after it was sent), whatever the timeout; a system libsrt hands one
    /// out early when a timeout shorter than the latency ends the wait.
    pub recv_timeout: Option<Duration>,
    /// The deadline for the whole connect, shared across the host's resolved
    /// addresses: each address gets the remaining time divided by the
    /// addresses left, and a single address gets the whole budget (see
    /// [`SrtSocket::connect_with`](crate::SrtSocket::connect_with)).
    /// Each attempt ends within about 10 ms of its share.
    /// `None` keeps libsrt's 3-second default as the budget. For radio links
    /// (LOS interruptions, antenna repointing) [`Self::sender_defaults`],
    /// [`Self::receiver_defaults`] and [`SrtUrl::connect`](crate::SrtUrl::connect)
    /// set it to 15s where it is unset.
    pub connect_timeout: Option<Duration>,
    /// `SRTO_PEERIDLETIMEO`: how long the connection may hear nothing from
    /// the peer before it breaks. `None` keeps libsrt's 5 s default.
    /// `Duration::ZERO` and anything above 2 147 483 ms are refused when the
    /// socket is configured: libsrt stores milliseconds in an `int` and
    /// multiplies by 1000.
    ///
    /// libsrt breaks a silent connection only after this time has elapsed
    /// and more than 16 expiry timers (about 5 s, at its 300 ms minimum
    /// interval) have fired, so a value below about 5 s does not detect a
    /// silent peer sooner. Raise it for links whose loss bursts outlast the
    /// default, and keep it well above the burst length or healthy
    /// connections break. A longer value delays the `ManagedTransport`
    /// reconnect, and with it the host re-resolve, after a silent peer.
    pub peer_idle_timeout: Option<Duration>,
    /// A managed sender's silent-peer window: its connection is abandoned
    /// when the peer has answered none of its sends for this long. Set by
    /// the `x-silentpeertimeout` URL key; refused by every SRT open;
    /// `managed_*_sender_from_url` (in [`crate::shells`]) reads it and dials
    /// without it. Arm a hand-built `ManagedTransport` with
    /// `ManagedTransport::with_silent_peer_timeout` and leave this `None`.
    ///
    /// The window must be longer than the link's round trip plus its
    /// jitter: an answer comes a round trip after a send, so with a shorter
    /// window every new connection is abandoned before its first answer can
    /// arrive, and a link that works keeps reconnecting (until
    /// `max_attempts`, if the policy has one). A window at or above
    /// libsrt's own break of a silent connection (about 5 s, unless
    /// [`peer_idle_timeout`](Self::peer_idle_timeout) raises it) never
    /// fires first. The behaviour was measured on Linux loopback only.
    pub silent_peer_timeout: Option<Duration>,
    /// SRT linger timeout. `None` preserves libsrt's default — which is
    /// `l_onoff=0, l_linger=0` (linger off; close returns immediately and
    /// data still queued in the send buffer is dropped). Note: this differs
    /// from the kernel SO_LINGER default; libsrt initializes its own
    /// `struct linger`. See `srtcore/socketconfig.h:333-336`.
    pub linger: Option<Duration>,

    // Latency / buffering
    pub latency: Option<Duration>,
    pub peer_latency: Option<Duration>,
    pub recv_latency: Option<Duration>,
    /// Receive buffer size in **bytes**, passed verbatim to `SRTO_RCVBUF`.
    ///
    /// libsrt converts the byte value to an internal buffer count by dividing
    /// by `(MSS - 28)` (header overhead) with a floor of 32 buffers.
    /// For high-latency links, size as `RCVBUF ≥ latency × bitrate`.
    /// Values above `i32::MAX` are rejected (`OptionError::OutOfRange`).
    ///
    /// **Ceiling:** libsrt silently clamps the stored size to the
    /// flow-control window ([`Self::flow_window_packets`], `SRTO_FC`,
    /// default 25600 packets — ≈ 37.7 MB at the default MSS) and still
    /// reports success. Requests above the ceiling emit a
    /// `tracing::warn!` naming both values; raise `flow_window_packets`
    /// together with this field to actually get a larger buffer.
    ///
    /// `None` leaves the libsrt default.
    pub recv_buf_bytes: Option<u32>,
    /// Send buffer size in **bytes**, passed verbatim to `SRTO_SNDBUF`.
    ///
    /// Same internal conversion as [`Self::recv_buf_bytes`]: libsrt divides
    /// by `(MSS - 28)` with a 32-buffer floor.
    /// Values above `i32::MAX` are rejected (`OptionError::OutOfRange`).
    ///
    /// `None` leaves the libsrt default.
    pub send_buf_bytes: Option<u32>,

    // Bandwidth
    pub max_bandwidth: Option<MaxBandwidth>,
    pub input_bandwidth: Option<u64>,
    pub overhead_bandwidth_pct: Option<u8>,

    // Wire / packet sizing
    pub mss: Option<u16>,
    pub payload_size: Option<u16>,

    /// Kernel UDP socket receive buffer in bytes (`SRTO_UDP_RCVBUF` —
    /// separate from SRT's own packet queue). For >25 Mbps streams,
    /// kernel UDP drops can masquerade as transmission losses; raising
    /// this helps.
    ///
    /// **Silent kernel clamp:** Linux caps the effective size at
    /// `net.core.rmem_max` without reporting an error, and the clamp is
    /// NOT visible through libsrt option readback (libsrt echoes the
    /// stored request, not the kernel's actual buffer). If a large value
    /// here doesn't cure drops, check `sysctl net.core.rmem_max`.
    pub udp_recv_buffer_bytes: Option<u32>,
    /// Kernel UDP socket send buffer in bytes (`SRTO_UDP_SNDBUF`). Same
    /// silent-clamp caveat as [`Self::udp_recv_buffer_bytes`], against
    /// `net.core.wmem_max`.
    pub udp_send_buffer_bytes: Option<u32>,

    // Identification
    pub stream_id: Option<StreamId>,
    /// Direction this socket is opened for. Drives `SRTO_SENDER` for
    /// HSv4-peer latency-negotiation compatibility. Defaults to
    /// `Role::Receiver` (libsrt default — `SRTO_SENDER=0`).
    pub role: Role,

    // Reliability / loss
    pub loss_max_ttl: Option<u32>,

    // Congestion / priority
    pub too_late_packet_drop: Option<bool>,
    /// Flow-control window in packets (`SRTO_FC`, libsrt default 25600).
    /// Also the hard ceiling for [`Self::recv_buf_bytes`] — libsrt
    /// silently clamps the receive buffer to this window, so raise both
    /// together for large-buffer configurations.
    pub flow_window_packets: Option<u32>,
    pub packet_filter: Option<PacketFilter>,
    pub congestion: Option<Congestion>,
}

impl SrtSocketConfig {
    /// Overwrites every field of `self` that `other` has set: this is the
    /// one "URL wins" rule, used wherever a parsed URL's keys are layered
    /// over a config built from other sources. `None` fields of `other`
    /// leave `self` alone, and [`role`](Self::role) is never touched
    /// because it is not a URL key.
    pub fn merge_from(&mut self, other: &SrtSocketConfig) {
        macro_rules! take {
            ($($f:ident),+ $(,)?) => {
                $(if other.$f.is_some() {
                    self.$f = other.$f.clone();
                })+
            };
        }
        take!(
            passphrase,
            key_length,
            send_timeout,
            recv_timeout,
            connect_timeout,
            peer_idle_timeout,
            silent_peer_timeout,
            linger,
            latency,
            peer_latency,
            recv_latency,
            recv_buf_bytes,
            send_buf_bytes,
            max_bandwidth,
            input_bandwidth,
            overhead_bandwidth_pct,
            mss,
            payload_size,
            udp_recv_buffer_bytes,
            udp_send_buffer_bytes,
            stream_id,
            loss_max_ttl,
            too_late_packet_drop,
            flow_window_packets,
            packet_filter,
            congestion,
        );
    }

    /// Returns a `SrtSocketConfig` pre-populated with the live-streaming sender
    /// preset suitable for radio-link MPEG-TS+SRT delivery from gimbaled
    /// platforms:
    ///
    /// - `connect_timeout = 15s` — accommodates LOS interruptions, antenna
    ///   repointing, and radio warm-up (libsrt default 3s is too short).
    /// - `linger = 5s` — drains a small backlog on graceful close without
    ///   stalling a reconnect cycle (libsrt default is off — drops queued
    ///   data on close).
    /// - `role = Role::Sender` — sets `SRTO_SENDER=1` for HSv4-peer
    ///   compatibility (older Teradek/Makito gear, cable-industry hardware).
    ///
    /// All other fields take their `Default` value. Use struct-update syntax
    /// to layer caller-specific fields:
    ///
    /// ```
    /// # use tst_srt::SrtSocketConfig;
    /// # use tst_srt::options::Passphrase;
    /// # let passphrase = Passphrase::new("secretsecretsecret").unwrap();
    /// let mut cfg = SrtSocketConfig::sender_defaults();
    /// cfg.passphrase = Some(passphrase);
    /// ```
    pub fn sender_defaults() -> Self {
        let mut cfg = Self::default();
        cfg.merge_sender_defaults();
        cfg
    }

    /// Apply sender defaults to fields the caller has not explicitly set.
    /// Preserves caller intent: only fills in `connect_timeout` if `None`,
    /// `linger` if `None`, and `role` if `Role::Receiver` (the default).
    /// Idempotent when called repeatedly on a sender-configured `SrtSocketConfig`.
    ///
    /// Useful when a caller has parsed configuration from another source
    /// (e.g. URL query parameters via `tst_srt::url::parse`) and wants to
    /// fill in the sender-pipeline defaults for any fields the source
    /// did not specify.
    ///
    /// # Note on Role ambiguity
    ///
    /// Because [`Role::Receiver`] is simultaneously the default value and
    /// the sentinel this method checks ("role unset → fill with Sender"),
    /// there is no way to distinguish "I want this socket to be a Receiver"
    /// from "I haven't set role yet." This method always promotes a
    /// Receiver-roled config to Sender. Callers who need an explicit
    /// Receiver role should not call `merge_sender_defaults` (use
    /// [`merge_receiver_defaults`](Self::merge_receiver_defaults) or set
    /// the role explicitly via other means after this method instead).
    pub fn merge_sender_defaults(&mut self) {
        if self.connect_timeout.is_none() {
            self.connect_timeout = Some(SENDER_DEFAULT_CONNECT_TIMEOUT);
        }
        if self.linger.is_none() {
            self.linger = Some(SENDER_DEFAULT_LINGER);
        }
        if self.role == Role::Receiver {
            self.role = Role::Sender;
        }
    }

    /// Returns a `SrtSocketConfig` pre-populated with the live-streaming
    /// receiver preset:
    ///
    /// - `connect_timeout = 15s` — caller-mode receivers face the same
    ///   radio-link rendezvous reality as senders.
    /// - `role = Role::Receiver` — does not set `SRTO_SENDER` (libsrt default).
    ///
    /// `linger` is left at `None` (libsrt default — off) because receivers
    /// have no outbound queue to drain.
    pub fn receiver_defaults() -> Self {
        let mut cfg = Self::default();
        cfg.merge_receiver_defaults();
        cfg
    }

    /// Apply receiver defaults to fields the caller has not explicitly set.
    /// Mirrors `merge_sender_defaults` for the receiver pipeline. Idempotent.
    /// The role field is left untouched: `Role::Receiver` is already the
    /// default, so no fill-in is needed.
    pub fn merge_receiver_defaults(&mut self) {
        if self.connect_timeout.is_none() {
            self.connect_timeout = Some(RECEIVER_DEFAULT_CONNECT_TIMEOUT);
        }
    }
}

/// The refusal every SRT open gives a config that carries a silent-peer
/// window: only a managed sender can use one, and it takes the window out
/// before it dials. Checked before any address is resolved.
pub(crate) fn refuse_silent_peer_window(cfg: &SrtSocketConfig) -> Result<(), OptionError> {
    if cfg.silent_peer_timeout.is_some() {
        return Err(OptionError::OutOfRange(
            "x-silentpeertimeout: managed SRT senders only \
             (a managed sender opened from an srt:// URL)"
                .to_string(),
        ));
    }
    Ok(())
}

/// Configuration for a listener (passive) socket.
///
/// The socket options are a [`SrtSocketConfig`] in [`socket`](Self::socket);
/// the listener applies every option that means something on a passive
/// socket: `passphrase`, `key_length`, `latency`, `peer_latency`,
/// `recv_latency`, `mss`, `flow_window_packets`, `recv_buf_bytes`,
/// `send_buf_bytes`, `max_bandwidth`, `input_bandwidth`,
/// `overhead_bandwidth_pct`, `payload_size`, `udp_recv_buffer_bytes`,
/// `udp_send_buffer_bytes`, `loss_max_ttl`, `too_late_packet_drop`,
/// `packet_filter`, `congestion`, `recv_timeout`, `peer_idle_timeout` and
/// `linger`. The rest (`connect_timeout`, `stream_id`, `role`) are
/// caller-side and are stored but not applied; a `silent_peer_timeout` is
/// refused (see [`SrtSocketConfig::silent_peer_timeout`]). `send_timeout` is not applied
/// to the listener either, but accepted sockets get it, and `recv_timeout`,
/// from this config.
/// Accepted sockets inherit the PRE options through libsrt.
/// The [`decider`](Self::decider) is in place before the listener listens.
/// So is [`default_rule`](Self::default_rule), the listen rules' default.
#[must_use]
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct SrtListenerConfig {
    /// The socket options the listener applies and its accepted sockets
    /// inherit.
    pub socket: SrtSocketConfig,
    /// Length of the pending-connection queue.
    pub backlog: u32,
    /// Sets `SO_REUSEADDR` on the listening socket.
    pub reuse_addr: bool,
    /// Asked at every handshake before the listen rules, for the
    /// listener's whole life; see [`ListenDecider`](crate::ListenDecider)
    /// for where it runs and what it must not do. `None` by default.
    pub decider: Option<crate::listen_rules::ListenDecider>,
    /// The listen rules' default rule from the moment the listener listens,
    /// [`ListenRule::Accept`](crate::ListenRule::Accept) by default.
    /// [`ListenRules::set_default`](crate::ListenRules::set_default)
    /// replaces it later. A `Reject` code libsrt cannot send is refused at
    /// bind with [`BindError::InvalidOption`](crate::BindError::InvalidOption).
    pub default_rule: crate::listen_rules::ListenRule,
}

impl Default for SrtListenerConfig {
    fn default() -> Self {
        Self {
            socket: SrtSocketConfig::default(),
            backlog: 5,
            reuse_addr: true,
            decider: None,
            default_rule: crate::listen_rules::ListenRule::Accept,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_default_is_unencrypted() {
        let cfg = SrtSocketConfig::default();
        assert!(cfg.passphrase.is_none());
        assert_eq!(cfg.key_length, None);
    }

    #[test]
    fn listener_default_has_backlog_5() {
        let cfg = SrtListenerConfig::default();
        assert_eq!(cfg.backlog, 5);
        assert!(cfg.reuse_addr);
    }

    #[test]
    fn sender_defaults_sets_three_fields() {
        let cfg = SrtSocketConfig::sender_defaults();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(15)));
        assert_eq!(cfg.linger, Some(Duration::from_secs(5)));
        assert_eq!(cfg.role, Role::Sender);
    }

    #[test]
    fn sender_defaults_leaves_other_fields_at_default() {
        let cfg = SrtSocketConfig::sender_defaults();
        assert!(cfg.passphrase.is_none());
        assert_eq!(cfg.key_length, None);
        assert!(cfg.send_timeout.is_none());
        assert!(cfg.recv_timeout.is_none());
        assert!(cfg.latency.is_none());
        assert!(cfg.peer_latency.is_none());
        assert!(cfg.recv_latency.is_none());
        assert!(cfg.recv_buf_bytes.is_none());
        assert!(cfg.send_buf_bytes.is_none());
        assert!(cfg.max_bandwidth.is_none());
        assert!(cfg.input_bandwidth.is_none());
        assert!(cfg.overhead_bandwidth_pct.is_none());
        assert!(cfg.mss.is_none());
        assert!(cfg.payload_size.is_none());
        assert!(cfg.udp_recv_buffer_bytes.is_none());
        assert!(cfg.udp_send_buffer_bytes.is_none());
        assert!(cfg.stream_id.is_none());
        assert!(cfg.loss_max_ttl.is_none());
        assert!(cfg.too_late_packet_drop.is_none());
        assert!(cfg.flow_window_packets.is_none());
        assert!(cfg.packet_filter.is_none());
        assert!(cfg.congestion.is_none());
    }

    #[test]
    fn merge_sender_defaults_fills_unset_fields() {
        let mut cfg = SrtSocketConfig::default();
        cfg.merge_sender_defaults();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(15)));
        assert_eq!(cfg.linger, Some(Duration::from_secs(5)));
        assert_eq!(cfg.role, Role::Sender);
    }

    #[test]
    fn merge_sender_defaults_is_idempotent() {
        let mut cfg = SrtSocketConfig::default();
        cfg.merge_sender_defaults();
        let after_first = cfg.clone();
        cfg.merge_sender_defaults();
        assert_eq!(cfg.connect_timeout, after_first.connect_timeout);
        assert_eq!(cfg.linger, after_first.linger);
        assert_eq!(cfg.role, after_first.role);
    }

    #[test]
    fn merge_sender_defaults_preserves_explicit_connect_timeout() {
        let mut cfg = SrtSocketConfig {
            connect_timeout: Some(Duration::from_secs(7)),
            ..Default::default()
        };
        cfg.merge_sender_defaults();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(7)));
        assert_eq!(cfg.linger, Some(Duration::from_secs(5)));
        assert_eq!(cfg.role, Role::Sender);
    }

    #[test]
    fn merge_sender_defaults_preserves_explicit_linger() {
        let mut cfg = SrtSocketConfig {
            linger: Some(Duration::from_secs(30)),
            ..Default::default()
        };
        cfg.merge_sender_defaults();
        assert_eq!(cfg.linger, Some(Duration::from_secs(30)));
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(15)));
        assert_eq!(cfg.role, Role::Sender);
    }

    #[test]
    fn receiver_defaults_sets_one_field() {
        let cfg = SrtSocketConfig::receiver_defaults();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(15)));
        // Role::Receiver is the default; receiver_defaults leaves it at default.
        assert_eq!(cfg.role, Role::Receiver);
        // Linger stays at libsrt default (None) — receivers have no outbound
        // queue to drain.
        assert!(cfg.linger.is_none());
    }

    #[test]
    fn merge_receiver_defaults_fills_unset_fields() {
        let mut cfg = SrtSocketConfig::default();
        cfg.merge_receiver_defaults();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(15)));
        assert_eq!(cfg.role, Role::Receiver);
        assert!(cfg.linger.is_none());
    }

    #[test]
    fn merge_receiver_defaults_preserves_explicit_connect_timeout() {
        let mut cfg = SrtSocketConfig {
            connect_timeout: Some(Duration::from_secs(7)),
            ..Default::default()
        };
        cfg.merge_receiver_defaults();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(7)));
        assert_eq!(cfg.role, Role::Receiver);
    }

    #[test]
    fn merge_receiver_defaults_preserves_explicit_sender_role() {
        // Explicit Role::Sender is not overridden by merge_receiver_defaults.
        let mut cfg = SrtSocketConfig {
            role: Role::Sender,
            ..Default::default()
        };
        cfg.merge_receiver_defaults();
        assert_eq!(cfg.role, Role::Sender);
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(15)));
    }

    #[test]
    fn merge_from_overwrites_only_the_fields_other_set() {
        let mut cfg = SrtSocketConfig {
            latency: Some(Duration::from_millis(100)),
            mss: Some(1200),
            key_length: Some(KeyLength::Aes256),
            role: Role::Sender,
            ..Default::default()
        };
        let other = SrtSocketConfig {
            latency: Some(Duration::from_millis(250)),
            recv_timeout: Some(Duration::from_millis(5)),
            // `role` is not a URL key: another config's role must not leak.
            role: Role::Receiver,
            ..Default::default()
        };
        cfg.merge_from(&other);
        assert_eq!(cfg.latency, Some(Duration::from_millis(250)));
        assert_eq!(cfg.recv_timeout, Some(Duration::from_millis(5)));
        assert_eq!(cfg.mss, Some(1200));
        assert_eq!(cfg.key_length, Some(KeyLength::Aes256));
        assert_eq!(cfg.role, Role::Sender);
    }

    #[test]
    fn merge_from_a_default_changes_nothing() {
        let mut cfg = SrtSocketConfig::sender_defaults();
        cfg.latency = Some(Duration::from_millis(7));
        let before = format!("{cfg:?}");
        cfg.merge_from(&SrtSocketConfig::default());
        assert_eq!(format!("{cfg:?}"), before);
    }

    #[test]
    fn listener_default_leaves_key_length_unset() {
        assert_eq!(SrtListenerConfig::default().socket.key_length, None);
    }
}
