//! One connection's TCP socket: a handle its reader and its writers share,
//! and the guard that hands it over at the connection's end when the peer
//! has not acknowledged everything.

use std::io::{self, ErrorKind, IoSlice};
use std::net::{Shutdown, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use socket2::SockRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tst_core::net::ended::{Cut, CutCause, EndedConnections};

/// A connection's socket. TLS runs over it as over a [`TcpStream`]; its
/// clones share the one descriptor.
#[derive(Clone, Debug)]
pub(crate) struct SharedTcp(Arc<TcpStream>);

impl SharedTcp {
    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    fn poll_write_with(
        &self,
        cx: &mut Context<'_>,
        write: impl Fn(&TcpStream) -> io::Result<usize>,
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.0.poll_write_ready(cx))?;
            match write(&self.0) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                r => return Poll::Ready(r),
            }
        }
    }
}

impl AsyncRead for SharedTcp {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            ready!(self.0.poll_read_ready(cx))?;
            match self.0.try_read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl AsyncWrite for SharedTcp {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_with(cx, |tcp| tcp.try_write(bytes))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_with(cx, |tcp| tcp.try_write_vectored(bufs))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(match SockRef::from(&*self.0).shutdown(Shutdown::Write) {
            // As a `TcpStream`'s shutdown: a peer that has reset the
            // connection has ended this side too.
            Err(e) if e.kind() == ErrorKind::NotConnected => Ok(()),
            r => r,
        })
    }
}

/// Dropped when the connection's task ends, on every way out: a return, an
/// abort, a panic, the runtime's shutdown, a TLS handshake that fails. The
/// task declares it before everything else that uses the socket, so it is
/// dropped last.
pub(crate) struct EndGuard {
    tcp: SharedTcp,
    peer: SocketAddr,
    ended: EndedConnections,
}

impl EndGuard {
    pub(crate) fn new(
        tcp: TcpStream,
        peer: SocketAddr,
        ended: EndedConnections,
    ) -> (Self, SharedTcp) {
        let tcp = SharedTcp(Arc::new(tcp));
        let guard = Self {
            tcp: tcp.clone(),
            peer,
            ended,
        };
        (guard, tcp)
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        self.ended.hold(SockRef::from(&*self.tcp.0), self.peer);
    }
}

/// The log line of an ended connection that was cut.
pub(crate) fn warn_cut(cut: &Cut) {
    let why = match (cut.reset, cut.cause) {
        (true, CutCause::Bound) => {
            "the peer did not acknowledge the last bytes within the undelivered timeout; \
             connection reset"
        }
        (true, CutCause::Cap) => {
            "as many ended connections with undelivered bytes are followed as there may be \
             sessions; connection reset to make room"
        }
        (true, CutCause::NotHeld) => {
            "no descriptor or thread left to follow an ended connection with undelivered \
             bytes; connection reset"
        }
        (false, _) => {
            "an ended connection with undelivered bytes could not be reset; the system keeps them"
        }
    };
    tracing::warn!(
        target: "tst_rtp::server",
        peer = %cut.peer,
        undelivered_bytes = cut.undelivered,
        "{why}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The events logged while it is the subscriber, each as one line.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<String>>>);

    impl tracing::field::Visit for Lines {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let mut lines = self.0.lock().unwrap();
            let line = lines.last_mut().unwrap();
            line.push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    impl tracing::Subscriber for Lines {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let m = event.metadata();
            let head = format!("{} {}", m.level(), m.target());
            self.0.lock().unwrap().push(head);
            event.record(&mut self.clone());
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Shutting a connection the peer has reset is no failure: the server
    /// reads on after a completed shutdown only.
    #[tokio::test]
    async fn a_shutdown_after_the_peers_reset_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tcp = SharedTcp(Arc::new(tcp));
        SockRef::from(&client)
            .set_linger(Some(std::time::Duration::ZERO))
            .unwrap();
        drop(client);
        assert!(tcp.read(&mut [0u8; 8]).await.is_err(), "no reset");
        tcp.shutdown().await.unwrap();
    }

    /// One warning a cut: the peer's address, how much was not acknowledged
    /// and why.
    #[test]
    fn a_cut_is_warned_of_with_the_peers_address() {
        let warned = |cause, reset| {
            let lines = Lines::default();
            tracing::subscriber::with_default(lines.clone(), || {
                warn_cut(&Cut {
                    peer: "192.0.2.7:5004".parse().unwrap(),
                    undelivered: 4_711,
                    cause,
                    reset,
                });
            });
            let lines = lines.0.lock().unwrap();
            let [line] = &lines[..] else {
                panic!("{lines:?}")
            };
            assert!(line.starts_with("WARN tst_rtp::server "), "{line}");
            assert!(line.contains(" peer=192.0.2.7:5004"), "{line}");
            assert!(line.contains(" undelivered_bytes=4711"), "{line}");
            line.clone()
        };
        let line = warned(CutCause::Bound, true);
        assert!(line.contains("within the undelivered timeout"), "{line}");
        assert!(line.contains("connection reset"), "{line}");
        let line = warned(CutCause::Cap, true);
        assert!(line.contains("to make room"), "{line}");
        let line = warned(CutCause::NotHeld, true);
        assert!(line.contains("no descriptor or thread"), "{line}");
        let line = warned(CutCause::Bound, false);
        assert!(line.contains("could not be reset"), "{line}");
    }
}
