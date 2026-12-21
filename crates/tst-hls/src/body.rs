//! The HTTP server's response body: small bodies held whole, segments read
//! from their file a chunk at a time, so a connection holds a few chunks of
//! a segment rather than all of it. A client that reads nothing holds about
//! 410 KB in the process at the default `send_buffer` (hyper's write queue
//! full), about 160 KB with the kernel's own sizing.

use std::fs::File;
use std::io::{self, Read};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use hyper::body::{Body, Frame, SizeHint};

/// The most a segment body reads from its file at a time.
const CHUNK: usize = 64 * 1024;

pub(crate) enum ResponseBody {
    /// A playlist or an error text; `None` once sent, or when empty.
    Whole(Option<Bytes>),
    /// A segment file and the bytes of it still to send.
    File { file: File, left: u64 },
}

impl ResponseBody {
    pub(crate) fn whole(bytes: impl Into<Bytes>) -> Self {
        let bytes = bytes.into();
        Self::Whole((!bytes.is_empty()).then_some(bytes))
    }

    /// The whole of `file`, its length taken now.
    pub(crate) fn file(file: File) -> io::Result<Self> {
        let left = file.metadata()?.len();
        Ok(Self::File { file, left })
    }
}

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    // The read is synchronous on the runtime thread: from the page cache a
    // chunk costs less than handing it to a blocking thread.
    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        match self.get_mut() {
            Self::Whole(bytes) => Poll::Ready(bytes.take().map(|b| Ok(Frame::data(b)))),
            Self::File { file, left } => {
                if *left == 0 {
                    return Poll::Ready(None);
                }
                let want = usize::try_from(*left).unwrap_or(usize::MAX).min(CHUNK);
                let mut buf = BytesMut::zeroed(want);
                let got = loop {
                    match file.read(&mut buf) {
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        other => break other,
                    }
                };
                Poll::Ready(Some(match got {
                    Ok(0) => Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the segment file ended before its length",
                    )),
                    Ok(n) => {
                        *left -= n as u64;
                        buf.truncate(n);
                        Ok(Frame::data(buf.freeze()))
                    }
                    Err(e) => Err(e),
                }))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Whole(bytes) => bytes.is_none(),
            Self::File { left, .. } => *left == 0,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Whole(bytes) => {
                SizeHint::with_exact(bytes.as_ref().map_or(0, |b| b.len() as u64))
            }
            Self::File { left, .. } => SizeHint::with_exact(*left),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every frame of `body`, polled to its end.
    fn frames(mut body: ResponseBody) -> Vec<Bytes> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut out = Vec::new();
        loop {
            match Pin::new(&mut body).poll_frame(&mut cx) {
                Poll::Ready(Some(frame)) => out.push(frame.unwrap().into_data().unwrap()),
                Poll::Ready(None) => break,
                Poll::Pending => panic!("a response body never waits"),
            }
        }
        assert!(body.is_end_stream());
        out
    }

    #[test]
    fn a_file_body_yields_its_exact_bytes_in_chunks_of_at_most_64_kib() {
        let path = std::env::temp_dir().join(format!("hls-body-{}", std::process::id()));
        let data: Vec<u8> = (0..3 * 65_536 + 1_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let body = ResponseBody::file(File::open(&path).unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(body.size_hint().exact(), Some(data.len() as u64));
        let chunks = frames(body);
        let largest = chunks.iter().map(Bytes::len).max().unwrap();
        assert!(largest <= 64 * 1024, "a chunk of {largest} bytes");
        assert_eq!(chunks.concat(), data);
    }

    #[test]
    fn a_whole_body_is_one_frame_and_an_empty_one_none() {
        let body = ResponseBody::whole(Bytes::from_static(b"x"));
        assert_eq!(body.size_hint().exact(), Some(1));
        assert_eq!(frames(body), [Bytes::from_static(b"x")]);
        let empty = ResponseBody::whole(Bytes::new());
        assert!(empty.is_end_stream());
        assert_eq!(empty.size_hint().exact(), Some(0));
        assert!(frames(empty).is_empty());
    }
}
