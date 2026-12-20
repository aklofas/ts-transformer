# Receive into a file

> **When to use this:** Archiving a stream or building a test fixture from a live producer.

> **Related:**
> - [guides/srt.md](/docs/guides/srt.md) — `SrtListenerBuilder`, `accept`, and the recv error variants
> - [Example: `srt_listener_to_file`](/examples/receiving/srt_listener_to_file.rs)

Reach for this when archiving a stream or building a test fixture from a live producer. `SrtListener::accept` returns a connected `SrtSocket`; wrapping it in an `SrtTransport` gives a recv loop that reads on to the end of the stream: when the sender closes, the transport hands out what libsrt still holds (each message at its play time, for at most one latency plus 50 ms) and then reports `Broken`. A loop over the bare socket that stops at its first `ConnectionBroken` can drop that tail (see the [SRT guide](/docs/guides/srt.md) for the raw loop).

A 1500-byte buffer comfortably fits SRT's default 1316-byte payload, so each `recv` returns one whole message. The match handles data, the end of the connection (`Broken`), and a defensive timeout (`Backpressure`, which only a receive timeout produces).

```rust,no_run
use tst_core::transport::{RecvTransport, TransportError};
use tst_srt::{SrtListenerBuilder, SrtTransport};
use std::fs::File;
use std::io::Write;
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Same bind-then-step pattern as SrtSocketBuilder: mutators return
    // `&mut Self`, terminal `bind` takes `&self`.
    let mut lb = SrtListenerBuilder::new();
    lb.latency(Duration::from_millis(120));
    let mut listener = lb.bind("0.0.0.0:9000")?;
    let (socket, _peer) = listener.accept()?;
    let mut rx = SrtTransport::new(socket);
    let mut out = File::create("out.ts")?;
    let mut buf = [0u8; 1500];
    loop {
        match rx.recv_bytes(&mut buf) {
            Ok(n) => out.write_all(&buf[..n])?,
            Err(TransportError::Broken { .. }) => break,
            Err(TransportError::Backpressure { .. }) => continue,
            Err(e) => return Err(Box::new(e)),
        }
    }
    Ok(())
}
```

Runnable: [examples/receiving/srt_listener_to_file.rs](/examples/receiving/srt_listener_to_file.rs).
