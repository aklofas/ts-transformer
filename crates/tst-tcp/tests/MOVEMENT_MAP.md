# tst-tcp integration-test map

The tst-tcp test suite uses **eleven standalone binaries** — one file per domain.
Unlike the crates that were reorganised into `#[path] mod` domain harnesses
(tst-rtp, tst-srt, …), tst-tcp's tests were small enough to stay as individual
top-level binaries; no test reorganisation has occurred. This file documents
what each binary covers.

## Current binaries

| Binary | Feature gates | What it covers |
|---|---|---|
| `net_loopback` | (default) | `TcpTransport` plain-TCP round-trip: listener→caller and caller→listener in both send and receive directions (4 combos). Smoke-tests the basic connection lifecycle. |
| `net_pipeline_round_trip` | (default) | Full pipeline shell: `MuxSender<TcpTransport>` → TCP loopback → `DemuxReceiver<TcpTransport>`. `ProgramMap` smoke: the demuxer recovers the program map. Also a cancel test for a managed TCP receive against a silent peer. |
| `net_partial_write` | (default) | A peer that stops reading mid-message stalls the send but never desyncs it — the sender keeps writing the remainder and the peer sees one contiguous stream once it resumes; a cancel bounds the stalled send with `ExplicitClose`. |
| `net_tls_hostname` | `tls` | TLS caller dials by hostname (`localhost`) and rustls verifies the `dnsName` SAN. Also confirms the negative: an IP-literal dial against a `dnsName`-only cert is rejected at the handshake, inside `connect`. Also handshake-timeout and explicit-close cases. |
| `net_tls_version` | `tls` | A client restricted to TLS 1.2 completes a `tcps://` handshake and echo round-trip against the listener. |
| `net_tls_cancel` | `tls` | `tcps://` receive path: a cancel reaches a recv parked inside a TLS read, whole plaintext is still delivered one socket read at a time, and `close_notify` is a clean EOF. Also the accepted-side send: a cancel reaches a send parked in the lazy TLS server handshake; a silent peer is Backpressure, a peer EOF mid-handshake is Broken. |
| `net_connect_timeout` | `tls`, Linux | A `tcps://` connect that runs out `connect_timeout` reports `ConnectTimeout`, like `tcp://`, against a listener with a full accept queue. |
| `net_connect_to` | (default; its `tls` module with `tls`; one test Linux only) | `TcpTransportBuilder::connect_to`: the given addresses are dialled in turn and the URL's host is not resolved; the host stays the TLS server name and the name the certificate is checked against; an empty list and an address that names no single host are refused before any socket and before the `ca` file is read. |
| `net_conformance` | (default) | The tst-core transport conformance kit over plain `tcp://` loopback pairs, including the cancel rows and the peer-EOF-is-not-a-cancel row. |
| `net_cancelled_reset` | (default; its `tls` module with `tls`; three tests Linux only) | A sender whose caller cancelled it resets the connection at its end when written bytes have not left the machine (`TcpTransport::abandon`, plain and `tcps://`); every other end (close, finish, drop, a managed wrapper, a binding layer's own wake, an end after `finish`) delivers every byte and an end of file, checked only once bytes were still held in the sender's kernel. |
| `net_send_deadline` | (default; its `tls` module with `tls`) | A send that reports `Backpressure` has taken nothing: through a slow or a stalled peer on a small window, plain and `tcps://`, and through `Sender` and `MuxSender`, the peer reads each byte once, in order (on Windows each test also requires that a send was refused); a cancel ends a send parked on a full buffer within about one tick; receives that run out their tick lose nothing. |
| `net_close` | (default; its `tls` module with `tls`; five tests Linux only) | The ordinary close of a sender: a receiver that writes before or during the close, or never, reads every byte and an end of file; over `tcps://` the records TLS still held reach a receiver that resumes inside the bound (through `close`, a dropped `Sender` or `MuxSender`, `MuxSender::close`), also when the receiver writes a record during the close; the write-out goes on while a slow receiver's kernel takes records (through `finish` and `MuxSender::close`), ends 5 s after the close began however often the kernel takes bytes (Linux), and ends within a tick at the caller's cancel (Linux); the read-on after a quick write-out still ends at the bound, and after a long one waits the bound from the last take, so a slow receiver that writes then still gets every byte (Linux); `finish` reports the records a receiver that took none for the bound lost, and (Linux) what a receiver's reset during the close dropped, also through `ManagedTransport` and a `Sender` over it; a cancel fired during the TLS write-out ends it, and `finish` then reports the cancel; after a wake alone it reports the records left; through `ManagedTransport`, `finish` reports the cancel only after the caller's; a receiver that writes during the TLS write-out still gets every byte; the close waits for its bound against a peer that stays open, ends at the peer's end of file, at the discard cap, at a cancel fired during it (also after a wake fired before it), and at once when nothing was sent; the caller's cancel before `finish` (on the transport, through `Sender`, through `MuxSender`) ends it within a tick; a watchdog's cancel ends a drain parked in `Sender::finish` or `Sender::close` and then the close within a tick; the caller's cancel racing the start of `Sender::close` ends it within a tick with one whole outcome; sixteen closes at once end together; `finish` after a send met the loss is `Broken`, and over a connection its owner had closed before the shell took it `Closed`. |

## Equivalence note

History only; the table above is the current layout.

No tests have been added, dropped, or renamed as part of any reorganisation.
