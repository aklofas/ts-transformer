//! [`RtspPush`]: a recording session and its data calls.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime};

use bytes::Bytes;
use tst_core::codec::annexb::nals;
use tst_core::mpegts::common::Pts90khz;
use tst_core::transport::{
    BrokenCause, EndReason, SocketStats, Transport, TransportCancel, TransportError,
};
use tst_pipeline::ending::{self, Ending};

use super::{
    PUSH_MP2T_MAX_PAYLOAD, PushCloseOutcome, PushCounters, PushDescription, PushError, PushStats,
    PushStatsHandle, Track, TrackKind, push_stats,
};
use crate::clock::RtpClock;
use crate::error::RtspError;
use crate::packet::{Chunk, RTP_HEADER_LEN};
use crate::rtcp::sender::{
    PushTimeline, ntp_from_system_time, random_cname, sender_report_compound,
};
use crate::rtsp::client::builder::RtspClientBuilder;
use crate::rtsp::client::media_queue::{MEDIA_QUEUE_BOUND, MediaWaitEnd};
use crate::rtsp::client::{CLOSE_JOIN_BOUND, CLOSE_TEARDOWN_BOUND, RtspCancelHandle, RtspClient};
use crate::rtsp::message::RtspMethod;
use crate::transport::{random_u32, record_end};

/// The largest RTP payload of a video packet: with the headers below it,
/// it fits a 1500-byte path.
const VIDEO_MAX_PAYLOAD: usize = 1400;

/// The largest RTP payload one interleaved frame carries (its 16-bit
/// length less the RTP header). A KLV unit up to it travels as one packet:
/// some receivers take each packet of the KLV track as a whole unit.
const KLV_MAX_PAYLOAD: usize = 65_535 - RTP_HEADER_LEN;

const TS_PACKET_LEN: usize = 188;
const TS_SYNC_BYTE: u8 = 0x47;

/// A recording RTSP session: what [`RtspClient::record`] and
/// [`RtspPush::connect`] return. It owns the client, its control
/// connection and its thread, and sends media to the server interleaved
/// on that connection.
///
/// A push announced as [`PushDescription::Mp2t`] takes whole TS packets
/// through [`Self::send_ts`], and is a
/// [`Transport`], so a sender shell
/// can own it. One announced as [`PushDescription::Elementary`] takes
/// access units and KLV units through [`Self::send_video`] and
/// [`Self::send_klv`].
///
/// # Example
///
/// ```no_run
/// use tst_rtp::{PushDescription, RtspClientBuilder, RtspPush};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let ts_packets = [0x47u8; 188];
/// let builder = RtspClientBuilder::new("rtsp://server.example/live")?;
/// let mut push = RtspPush::connect(builder, &PushDescription::Mp2t)?;
/// push.send_ts(&ts_packets)?;
/// push.close()?;
/// # Ok(())
/// # }
/// ```
///
/// # Blocking
///
/// A data call returns once its packets are queued for the client's
/// thread, not once they are on the wire. The queue is bounded: against a
/// server that reads slowly a data call waits for room. The wait ends when
/// room frees, within about 100 ms of a cancel
/// ([`Self::cancel_handle`], from any thread), when the session ends, and
/// when this machine's kernel has taken no byte of the connection for 5 s,
/// which ends the connection. The kernel goes on taking bytes until its
/// own buffers and the server's are full, so the 5 s start only some time
/// after a server stops reading. Nor is it a bound on the whole wait: a
/// server that keeps taking a few bytes within every 5 s holds the call
/// for as long as it does so, and the cancel handle is the way out.
///
/// [`Self::close`] and [`Transport::close`] wait for the queued media to
/// be written before they send TEARDOWN, and that wait has the same three
/// ends and, like a data call's, no total bound; so has the wait of
/// [`Self::pause`]. A sender shell over a push closes its transport when
/// it is finished and also when it is dropped unfinished, so both wait
/// that way. `MuxSender::close` does not: it sets the cancel first, so
/// over a push it drops what is queued and waits for nothing. To have the
/// queue written, end a push under a `MuxSender` with `MuxSender::finish`. A plain
/// `Sender` has no such pair: in Rust its `close` sets no cancel and
/// waits as its drop does.
/// Dropping the push itself does not wait for the queue: it sets the
/// cancel, discards what is queued, writes TEARDOWN, waiting up to 500 ms
/// for the kernel to take its bytes and not for its reply, and leaves the
/// thread to end on its own.
///
/// # Keepalive
///
/// A server may end a session it reads nothing from for its own timeout
/// (10 s on some servers by default), whatever session timeout it
/// advertised. A push that can stay silent that long needs keepalive pings
/// more often than the timeout:
/// [`RtspClientBuilder::keepalive_interval`]. The pings come from the
/// builder: a client made by [`RtspClient::connect`] and its siblings
/// sends none.
///
/// # Pause
///
/// After [`Self::pause`] the data calls still queue and write their
/// packets; some servers end the session on a packet sent while it is
/// paused.
///
/// # How it ends
///
/// [`Self::end_reason`] names the end; the first reason recorded stays. A
/// data call after the end returns:
///
/// - [`TransportError::ExplicitClose`] once the cancel handle has fired,
///   whatever else has happened (the reason recorded is then `Cancelled`
///   unless the session had ended before). The session itself stays open
///   until the push is closed or dropped.
/// - [`TransportError::Closed`] after [`Transport::close`].
/// - [`TransportError::Broken`] with [`BrokenCause::CleanEof`] when the
///   server closed the connection (`CleanTeardown`).
/// - [`TransportError::Broken`] with [`BrokenCause::Unspecified`] when the
///   connection failed, or this machine's kernel took no byte of it for
///   5 s (`TransportFailed`; `KeepaliveFailed` when the bytes it did not
///   take begin with a keepalive ping, and when a ping could not be
///   built), the server answered a keepalive ping `454`
///   (`SessionExpired`), or the server broke the message framing
///   (`ProtocolError`).
///
/// The `errno_code` of a `Broken` from a push is always `None`: a failed
/// connection is named in the error's text only.
///
/// The client resets the connection in three cases. Its own 5 s write stall
/// ends it: this machine's kernel took no byte of the connection for 5 s,
/// which a server that has stopped reading causes, and so does one that
/// reads so slowly that its window opens less often than that (measured on
/// loopback at 8 and 16 KB/s). On Linux and Android, the caller cancelled
/// the push before its end began, and the kernel still holds bytes of the
/// connection that it has not sent at all when the client's thread drops it:
/// [`close`](Self::close) after a cancel fired through
/// [`cancel_handle`](Self::cancel_handle) or the push's
/// [`Transport::cancel_handle`], [`Transport::abandon`], or a sending shell's
/// end after that cancel. The server then reads what had reached it, then
/// the reset. What the kernel had not sent is lost, the TEARDOWN with it when
/// it was among that; the kernel goes on sending until the connection closes,
/// so a server can also read the TEARDOWN and then meet the reset. A server
/// that reads normally sees the same when the cancel comes right after a
/// burst of media (measured on loopback: 0 to 3.4 % of such ends, depending
/// on the machine's load; 40 % on a path of 50 ms and 20 Mbit/s). A cancel
/// that lands after the end began does not count, nor one the library fires
/// itself, inside a drop or a shell's own close. And on Linux and Android,
/// the server has not acknowledged everything when
/// [`RtspClientBuilder::undelivered_timeout`](crate::RtspClientBuilder::undelivered_timeout)
/// (10 s by default) has passed since any other end: the client's thread
/// follows the ended connection until then, no call waits for it, and
/// [`PushStats::undelivered_bytes`] counts the bytes not acknowledged then.
///
/// Every other end closes the connection in order, even to a server that
/// has stopped reading: a drop, after a cancel too; [`Transport::close`]; a
/// cancel followed by a close on macOS and Windows, which give no count of
/// unsent bytes. What the kernel still holds is then the server's to read
/// within that timeout on Linux and Android, and stays with the system on
/// macOS and Windows; it is at most the send buffer the system grants
/// ([`RtspClientBuilder::sndbuf`](crate::RtspClientBuilder::sndbuf)). A
/// [`close`](Self::close) without a cancel first sends what is queued, so to
/// a server that has stopped reading it is ended by the write stall, with a
/// reset.
///
/// # Send
///
/// This type is `Send` and not `Sync`: one thread sends, and another ends
/// a waiting send through the cancel handle.
pub struct RtspPush {
    client: RtspClient,
    session_id: String,
    tracks: Vec<Track>,
    /// The media timeline the elementary tracks share, from the first
    /// data call on.
    timeline: Option<PushTimeline>,
    /// The RTP timestamps of an MPEG-TS track.
    clock: RtpClock,
    cname: String,
    /// Packets, bytes and sender reports sent, shared with every
    /// [`PushStatsHandle`].
    counters: Arc<PushCounters>,
    /// What the frames last handed to the media queue carry.
    pub(super) queued: QueuedKinds,
    paused: bool,
    /// [`Transport::close`] has run.
    closed: bool,
    /// How the first close ended, shared with every [`PushStatsHandle`].
    close_outcome: Arc<OnceLock<PushCloseOutcome>>,
    /// Added to the time the report schedule reads.
    #[cfg(test)]
    pub(super) clock_skew: std::time::Duration,
    /// What [`Self::end_reason`] read at the moment the close outcome was
    /// set: `None` until a close sets it.
    #[cfg(test)]
    pub(super) end_reason_at_outcome: Option<Option<EndReason>>,
}

impl std::fmt::Debug for RtspPush {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspPush")
            .field("session_id", &self.session_id)
            .field("tracks", &self.tracks.len())
            .field("paused", &self.paused)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

// Before the client's own drop, which fires the push's cancel: a drop ends
// in order after the caller's cancel too, unless a binding's ending scope
// says otherwise.
impl Drop for RtspPush {
    fn drop(&mut self) {
        self.client.driver.decide_ending(ending::at_end_of(None));
    }
}

/// A whole `$` frame on `channel`: `parts`, one after the other.
/// [`TransportError::TooLarge`] when they are more than the frame's 16-bit
/// length can announce.
pub(super) fn frame(channel: u8, parts: &[&[u8]]) -> Result<Bytes, TransportError> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    let announced = u16::try_from(len).map_err(|_| TransportError::TooLarge {
        len,
        max: usize::from(u16::MAX),
    })?;
    let mut out = Vec::with_capacity(4 + len);
    out.push(b'$');
    out.push(channel);
    out.extend_from_slice(&announced.to_be_bytes());
    for part in parts {
        out.extend_from_slice(part);
    }
    Ok(Bytes::from(out))
}

fn broken(msg: impl Into<String>, cause: BrokenCause) -> TransportError {
    TransportError::Broken {
        msg: msg.into(),
        errno_code: None,
        cause,
    }
}

/// What a frame handed to the media queue carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Queued {
    /// An RTP packet of a data call.
    Media,
    /// A sender report.
    Report,
}

/// What the frames last handed to the media queue carry, newest last: as
/// many as the queue holds. The queue's close drops the frames it still
/// holds, which are the newest ones, so its count of dropped frames names
/// the last frames noted here.
#[derive(Debug, Default)]
pub(super) struct QueuedKinds(VecDeque<Queued>);

impl QueuedKinds {
    /// The queue took a frame of `kind`.
    pub(super) fn note(&mut self, kind: Queued) {
        if self.0.len() == MEDIA_QUEUE_BOUND {
            self.0.pop_front();
        }
        self.0.push_back(kind);
    }

    /// Whether an RTP packet is among the last `frames` frames noted.
    pub(super) fn media_among_last(&self, frames: u64) -> bool {
        let frames = usize::try_from(frames).unwrap_or(usize::MAX);
        self.0
            .iter()
            .rev()
            .take(frames)
            .any(|k| *k == Queued::Media)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    #[cfg(test)]
    pub(super) fn kinds(&self) -> Vec<Queued> {
        self.0.iter().copied().collect()
    }
}

/// Whether [`RtspPush::close`] lost media: its wait for the queue ended on
/// the queue's close, the session had expired, and among the `dropped`
/// frames the queue's close discarded is an RTP packet an earlier data
/// call had queued. Sender reports dropped (the close's own, a pause's, or
/// the one ahead of a packet the queue then refused) are not media; a
/// refused packet was never queued.
pub(super) fn media_lost(
    drained: Result<(), MediaWaitEnd>,
    reason: Option<EndReason>,
    queued: &QueuedKinds,
    dropped: u64,
) -> bool {
    drained == Err(MediaWaitEnd::Ended)
        && reason == Some(EndReason::SessionExpired)
        && queued.media_among_last(dropped)
}

impl RtspPush {
    pub(super) fn new(client: RtspClient, session_id: String, tracks: Vec<Track>) -> Self {
        Self {
            client,
            session_id,
            tracks,
            timeline: None,
            clock: RtpClock::new(random_u32()),
            cname: random_cname(),
            counters: Arc::default(),
            queued: QueuedKinds::default(),
            paused: false,
            closed: false,
            close_outcome: Arc::default(),
            #[cfg(test)]
            clock_skew: std::time::Duration::ZERO,
            #[cfg(test)]
            end_reason_at_outcome: None,
        }
    }

    /// Connect, ANNOUNCE `desc`, SETUP every track and RECORD, in one
    /// call: [`RtspClientBuilder::connect`], then
    /// [`RtspClient::announce`], [`RtspClient::setup_record`] and
    /// [`RtspClient::record`].
    ///
    /// # Errors
    ///
    /// The first error of those four calls. The connection is closed on
    /// any of them; with a session open, TEARDOWN is written first.
    pub fn connect(builder: RtspClientBuilder, desc: &PushDescription) -> Result<Self, RtspError> {
        let mut client = builder.connect()?;
        client.announce(desc)?;
        client.setup_record()?;
        client.record()
    }

    /// Send whole TS packets as one RTP packet on an MPEG-TS push: `ts` is
    /// a multiple of 188 bytes, at most [`PUSH_MP2T_MAX_PAYLOAD`], and
    /// each packet starts with the sync byte `0x47`.
    ///
    /// # Errors
    ///
    /// Once the push is closed, cancelled or has ended: as the type's
    /// "How it ends" lists. A send refused so has queued nothing, not even
    /// a due sender report that goes ahead of its packet. Once its frames
    /// are queued the call returns `Ok`; an end after that is reported by
    /// the next call or by [`Self::close`]. On an open push, with nothing
    /// sent:
    ///
    /// - [`TransportError::TooLarge`] for more than
    ///   [`PUSH_MP2T_MAX_PAYLOAD`] bytes.
    /// - [`TransportError::Broken`] for a payload that is empty, not whole
    ///   TS packets, or holds a packet without the sync byte, and for any
    ///   payload on a push that announced elementary streams. These leave
    ///   the session open.
    pub fn send_ts(&mut self, ts: &[u8]) -> Result<(), TransportError> {
        self.check_open()?;
        let Some(at) = self.track(|kind| kind == TrackKind::Mp2t) else {
            return Err(broken(
                "this push announced elementary streams and takes no MPEG-TS",
                BrokenCause::Unspecified,
            ));
        };
        if ts.len() > PUSH_MP2T_MAX_PAYLOAD {
            return Err(TransportError::TooLarge {
                len: ts.len(),
                max: PUSH_MP2T_MAX_PAYLOAD,
            });
        }
        let whole_packets = !ts.is_empty()
            && ts
                .chunks(TS_PACKET_LEN)
                .all(|p| p.len() == TS_PACKET_LEN && p[0] == TS_SYNC_BYTE);
        if !whole_packets {
            return Err(broken(
                "an MPEG-TS payload is whole 188-byte packets, each starting 0x47",
                BrokenCause::Unspecified,
            ));
        }
        // A wall-clock pair: the payload's own clock is the PCR inside it.
        let ntp = ntp_from_system_time(SystemTime::now());
        let rtp = self.clock.now_ticks();
        self.send_packets(at, ntp, rtp, [(ts, false)])
    }

    /// Send one video access unit on an elementary push. `annexb` is the
    /// access unit in Annex B form (NAL units behind start codes) and
    /// `pts` its presentation time; successive calls are in decoding
    /// order. A NAL unit over 1400 bytes is fragmented. The parameter sets
    /// travel only where the access unit carries them.
    ///
    /// `pts` is taken as given: pass one that keeps counting and does not
    /// wrap at 33 bits as a timestamp read from MPEG-TS does. The clock of
    /// the sender reports follows it, so a value that jumps back moves
    /// that clock back with it.
    ///
    /// # Errors
    ///
    /// - [`PushError::Transport`] once the push is closed, cancelled or
    ///   has ended: as the type's "How it ends" lists. The cancel or the
    ///   session's end during the call can leave the access unit sent in
    ///   part.
    /// - [`PushError::NoSuchTrack`] on an MPEG-TS push, with nothing sent.
    /// - [`PushError::Empty`] for an access unit with no NAL unit, with
    ///   nothing sent.
    pub fn send_video(&mut self, annexb: &[u8], pts: Pts90khz) -> Result<(), PushError> {
        self.check_open()?;
        let at = self
            .track(|kind| matches!(kind, TrackKind::H264 | TrackKind::H265))
            .ok_or(PushError::NoSuchTrack("video"))?;
        let chunks = match self.tracks[at].kind {
            TrackKind::H265 => crate::h265::packetizer::packetize(nals(annexb), VIDEO_MAX_PAYLOAD),
            _ => crate::h264::packetizer::packetize(nals(annexb), VIDEO_MAX_PAYLOAD),
        };
        if chunks.is_empty() {
            return Err(PushError::Empty("access unit"));
        }
        Ok(self.send_unit(at, pts, &chunks)?)
    }

    /// Send one KLV unit on an elementary push announced with KLV. `klv`
    /// is the whole unit (a local or universal set, without a metadata
    /// access unit header) and `pts` its presentation time, on the
    /// timeline of the video's and, like it, one that does not wrap (see
    /// [`Self::send_video`]). A unit up to 65 523 bytes is one RTP packet;
    /// a larger one is split.
    ///
    /// # Errors
    ///
    /// - [`PushError::Transport`] once the push is closed, cancelled or
    ///   has ended: as the type's "How it ends" lists.
    /// - [`PushError::NoSuchTrack`] on a push without a KLV track, with
    ///   nothing sent.
    /// - [`PushError::Empty`] for an empty unit, with nothing sent.
    pub fn send_klv(&mut self, klv: &[u8], pts: Pts90khz) -> Result<(), PushError> {
        self.check_open()?;
        let at = self
            .track(|kind| kind == TrackKind::Klv)
            .ok_or(PushError::NoSuchTrack("KLV"))?;
        if klv.is_empty() {
            return Err(PushError::Empty("KLV unit"));
        }
        let chunks = crate::klv::packetizer::packetize(klv, KLV_MAX_PAYLOAD);
        Ok(self.send_unit(at, pts, &chunks)?)
    }

    /// Pause the recording: a last sender report per track is queued, the
    /// call waits until the queued media is written (see the type's
    /// "Blocking"), and then PAUSE is sent. [`Self::resume`] records
    /// again.
    ///
    /// # Errors
    ///
    /// - [`RtspError::LocalCancel`] when the cancel handle is set or fires
    ///   during the wait or before the reply; PAUSE is not sent once the
    ///   wait has seen it.
    /// - [`RtspError::NotAllowed`], with nothing written, on a push that
    ///   is already paused, after [`Transport::close`], and on a session
    ///   that has ended with its connection still open: the server
    ///   answered a keepalive ping `454` ([`Self::end_reason`] is
    ///   `SessionExpired`).
    /// - [`RtspError::Protocol`] with the status when the server answers
    ///   anything but a `2xx`; the session is left as it is.
    /// - [`RtspError::Io`], [`RtspError::Timeout`] and the other errors of
    ///   a request.
    pub fn pause(&mut self) -> Result<(), RtspError> {
        self.check_not_closed()?;
        // Before the request: some servers close the connection on a frame
        // that follows a PAUSE.
        if self.flush() == Err(MediaWaitEnd::Cancelled) {
            return Err(RtspError::LocalCancel);
        }
        self.request(RtspMethod::Pause)?;
        self.paused = true;
        Ok(())
    }

    /// Send RECORD again on a paused push.
    ///
    /// # Errors
    ///
    /// - [`RtspError::NotAllowed`], with nothing written, on a push that
    ///   is not paused, after [`Transport::close`], and on a session that
    ///   has ended with its connection still open: the server answered a
    ///   keepalive ping `454` ([`Self::end_reason`] is `SessionExpired`).
    /// - [`RtspError::Protocol`] with the status when the server answers
    ///   anything but a `2xx`; the session is left as it is.
    /// - [`RtspError::LocalCancel`], [`RtspError::Io`],
    ///   [`RtspError::Timeout`] and the other errors of a request.
    pub fn resume(&mut self) -> Result<(), RtspError> {
        self.check_not_closed()?;
        self.request(RtspMethod::Record)?;
        self.paused = false;
        Ok(())
    }

    /// End the session and the client: queue a last sender report per
    /// track, wait for the queued media to be written (see the type's
    /// "Blocking"), then [`RtspClient::close`]: TEARDOWN with one 500 ms
    /// bound over writing it and its reply, then up to 2 s for the
    /// client's thread to end.
    ///
    /// `Ok(())` means the queued media was written and the server accepted
    /// the TEARDOWN. A wait ended by the cancel or by the session's end
    /// goes straight on to the TEARDOWN, and what was still queued is
    /// dropped. The result is then an error, the first of these that
    /// applies: on a push whose cancel has fired,
    /// [`RtspError::LocalCancel`]; on a session the server forgot, with
    /// RTP packets among what was dropped, [`RtspError::Protocol`] with
    /// code `454`, whatever the TEARDOWN is answered; after the connection
    /// ended, [`RtspError::Io`], as the TEARDOWN cannot be written. One
    /// such end is not an error in itself: a session the server forgot
    /// from which only sender reports were dropped lost no media, and the
    /// result is the TEARDOWN's own, `Ok(())` when the server accepts it.
    ///
    /// The end reason it leaves, unless one was recorded before, is
    /// `CleanTeardown` when the server accepts the TEARDOWN (`2xx` or
    /// `454`) on a push that was not cancelled, and `Cancelled` otherwise.
    ///
    /// This `close` takes the push by value. On a `&mut RtspPush` with
    /// [`Transport`] in scope, `push.close()` is [`Transport::close`],
    /// which reports nothing and does not wait for the thread; to call
    /// this one, name it: `RtspPush::close(push)`.
    ///
    /// # Errors
    ///
    /// In this order:
    ///
    /// - [`RtspError::LocalCancel`] on a cancelled push (the TEARDOWN is
    ///   still written): the cancel was set before the close, or fired
    ///   during it and the close did not succeed. It comes before the
    ///   loss below: a close that lost media and whose cancel has fired
    ///   by the time it returns reports the cancel.
    /// - [`RtspError::Protocol`] with code `454` when the server had
    ///   forgotten the session (the end reason is `SessionExpired`) and
    ///   media was lost: RTP packets the push's earlier data calls had
    ///   queued were dropped before being written. The TEARDOWN is still
    ///   sent, and the loss is reported whatever becomes of it: a server
    ///   that accepts it (it answers `454` too) does not make the close a
    ///   success, and a refusal with another status, a timeout or a failed
    ///   connection does not take the place of the `454`. A session the
    ///   server forgot with no such packet dropped (every packet written,
    ///   or only sender reports left in the queue) reports the TEARDOWN's
    ///   result.
    /// - Otherwise the TEARDOWN's result, as [`RtspClient::close`] reports
    ///   it: a refusal is [`RtspError::Protocol`] with its status, an
    ///   unanswered one [`RtspError::Timeout`], one on a connection that
    ///   has ended [`RtspError::Io`].
    ///
    /// The client's thread is stopped on every outcome. The call first waits
    /// for the media still queued, so to a server that has stopped reading it
    /// ends at the client's 5 s write stall, which resets the connection (see
    /// "How it ends"). After a cancel it waits neither for the queued media
    /// nor for the TEARDOWN's reply, only up to 500 ms for the TEARDOWN to be
    /// written and up to 2 s for the thread, and on Linux and
    /// Android it resets the connection when the kernel still holds bytes of
    /// it that it has not sent.
    ///
    /// The case of the result is kept as the push's close outcome
    /// ([`PushStatsHandle::close_outcome`]), unless an earlier
    /// [`Transport::close`] left one.
    pub fn close(mut self) -> Result<(), RtspError> {
        self.client.driver.decide_ending(ending::at_end(&self));
        self.close_with(|client| client.end_within(CLOSE_JOIN_BOUND))
    }

    /// What both closes do and report: wait for the queued media, end the
    /// session through `tear_down`, and work out the report in the order
    /// [`Self::close`] documents. The first close's report is kept as the
    /// close outcome, last: whatever `tear_down` records is seen by a
    /// reader of the outcome.
    fn close_with(
        &mut self,
        tear_down: impl FnOnce(&mut RtspClient) -> Result<(), RtspError>,
    ) -> Result<(), RtspError> {
        let drained = if self.closed { Ok(()) } else { self.flush() };
        // A session that expired leaves its connection open: the TEARDOWN
        // below is written, perhaps with media dropped before it.
        let lost = media_lost(
            drained,
            self.client.life.end_reason.get(),
            &self.queued,
            self.client.driver.frames_dropped_at_close(),
        );
        let torn_down = tear_down(&mut self.client);
        // Read before the client is dropped: its drop sets the cancel.
        let cancelled = self.client.cancel.is_cancelled();
        // The loss, whatever the TEARDOWN came to: a caller that reads any
        // other result takes every queued packet as written. A cancel that
        // has fired comes before it, as for every call that fails.
        let report = if !lost {
            torn_down
        } else if cancelled {
            Err(RtspError::LocalCancel)
        } else {
            Err(RtspError::Protocol {
                code: 454,
                reason: "Session Not Found".into(),
            })
        };
        #[cfg(test)]
        if self.close_outcome.get().is_none() {
            self.end_reason_at_outcome = Some(self.client.life.end_reason.get());
        }
        let _ = self.close_outcome.set(PushCloseOutcome::of(&report, lost));
        report
    }

    /// A handle that ends a waiting data call, `pause` or `close` from
    /// any thread. A cancelled push queues no more media. Its requests
    /// are still written: a `resume`, and the TEARDOWN of closing or
    /// dropping it. A cancel fired before the push's end begins makes
    /// [`Self::close`] reset the connection, on Linux and Android, when the
    /// kernel still holds bytes of it that it has not sent (see the type's
    /// "How it ends").
    pub fn cancel_handle(&self) -> RtspCancelHandle {
        self.client.cancel_handle()
    }

    /// False once the session is known dead: the control connection
    /// ended, a keepalive ping was answered `454`, or [`Transport::close`]
    /// has run. When it turns false for one of the first two,
    /// [`Self::end_reason`] already names the end.
    pub fn is_session_alive(&self) -> bool {
        !self.closed && self.client.is_session_alive()
    }

    /// Why the session ended, once it has; the first reason recorded
    /// stays. See the type's "How it ends".
    pub fn end_reason(&self) -> Option<EndReason> {
        self.client.life.end_reason.get()
    }

    /// The push's counters now.
    pub fn stats(&self) -> PushStats {
        push_stats(
            &self.counters,
            &self.client.frames_dropped_inbound,
            self.client.driver.frames_dropped_at_close(),
            &self.client.undelivered,
            self.tracks.iter().map(|t| &*t.rtcp),
        )
    }

    /// A reader of [`Self::stats`], [`Self::end_reason`] and the outcome
    /// of the push's close that outlives the push and never waits for it:
    /// take it before the push moves to the thread that sends, into a
    /// shell, or behind a binding's lock.
    #[must_use]
    pub fn stats_handle(&self) -> PushStatsHandle {
        PushStatsHandle {
            counters: Arc::clone(&self.counters),
            frames_dropped_inbound: Arc::clone(&self.client.frames_dropped_inbound),
            undelivered: Arc::clone(&self.client.undelivered),
            media: self.client.driver.media_queue(),
            rtcp: self.tracks.iter().map(|t| Arc::clone(&t.rtcp)).collect(),
            end_reason: self.client.life.end_reason.clone(),
            close_outcome: Arc::clone(&self.close_outcome),
        }
    }

    /// The session id the server named at SETUP.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The client under the push, for a test that watches its queue or
    /// keeps its end reason past `close`.
    #[cfg(test)]
    pub(super) fn client(&self) -> &RtspClient {
        &self.client
    }

    /// The first track of a kind `wanted` accepts.
    fn track(&self, wanted: impl Fn(TrackKind) -> bool) -> Option<usize> {
        self.tracks.iter().position(|t| wanted(t.kind))
    }

    /// The time the report schedule reads.
    #[cfg(not(test))]
    fn now(&self) -> Instant {
        Instant::now()
    }

    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + self.clock_skew
    }

    /// Refuse a control call after [`Transport::close`], whose stopped
    /// thread would answer one way while it still runs and another once
    /// it has ended.
    fn check_not_closed(&self) -> Result<(), RtspError> {
        if self.closed {
            return Err(RtspError::NotAllowed {
                detail: "the push is closed",
            });
        }
        Ok(())
    }

    /// Refuse a data call on a push the caller has closed or cancelled.
    fn check_open(&self) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        if self.client.cancel.is_cancelled() {
            return Err(self.cancelled());
        }
        Ok(())
    }

    /// The caller's cancel ended a data call. The caller's thread records
    /// it: the client's thread does not act on the cancel.
    fn cancelled(&self) -> TransportError {
        record_end(&self.client.life.end_reason, EndReason::Cancelled);
        TransportError::ExplicitClose
    }

    /// What a data call reports when the media queue did not take its
    /// frame.
    pub(super) fn refusal(&self, end: MediaWaitEnd) -> TransportError {
        if end == MediaWaitEnd::Cancelled || self.client.cancel.is_cancelled() {
            return self.cancelled();
        }
        match self.client.life.end_reason.get() {
            // The queue closed with nothing recorded: the client's thread
            // is gone.
            None => TransportError::Closed,
            Some(EndReason::Cancelled) => TransportError::ExplicitClose,
            Some(EndReason::CleanTeardown) => {
                broken("the server closed the connection", BrokenCause::CleanEof)
            }
            Some(EndReason::SessionExpired) => broken(
                "the server no longer knows the session",
                BrokenCause::Unspecified,
            ),
            Some(
                EndReason::TransportFailed { msg }
                | EndReason::KeepaliveFailed { msg }
                | EndReason::ProtocolError { msg },
            ) => broken(msg, BrokenCause::Unspecified),
            Some(other) => broken(
                format!("the session ended: {other:?}"),
                BrokenCause::Unspecified,
            ),
        }
    }

    /// Hand one frame of `kind` to the client's thread, waiting while its
    /// queue is full, and note what it carries.
    fn enqueue(&mut self, frame: Bytes, kind: Queued) -> Result<(), MediaWaitEnd> {
        self.client.driver.send_media(frame, &self.client.cancel)?;
        self.queued.note(kind);
        Ok(())
    }

    /// [`Self::enqueue`] for a data call.
    fn queue(&mut self, frame: Bytes, kind: Queued) -> Result<(), TransportError> {
        self.enqueue(frame, kind).map_err(|end| self.refusal(end))
    }

    /// A sender report of track `at` that pairs `ntp` with `rtp`.
    fn report(&self, at: usize, ntp: u64, rtp: u32) -> Result<Bytes, TransportError> {
        let track = &self.tracks[at];
        let (packets, octets) = track.state.counts();
        let report =
            sender_report_compound(track.state.ssrc, ntp, rtp, packets, octets, &self.cname);
        frame(track.channels.1, &[report.as_slice()])
    }

    /// One unit of an elementary track, stamped with `pts` on the push's
    /// timeline.
    fn send_unit(
        &mut self,
        at: usize,
        pts: Pts90khz,
        chunks: &[Chunk],
    ) -> Result<(), TransportError> {
        let pts = pts.as_ticks();
        // Both tracks' reports pair their RTP times with one clock, so the
        // server can place a KLV unit against the video.
        let ntp = self
            .timeline
            .get_or_insert_with(|| PushTimeline::new(SystemTime::now()))
            .ntp_at(pts);
        let rtp = self.tracks[at].state.rtp_timestamp(pts);
        self.send_packets(
            at,
            ntp,
            rtp,
            chunks.iter().map(|c| (c.payload.as_slice(), c.marker)),
        )
    }

    /// Queue `packets` (payload, marker) of track `at`, all at RTP time
    /// `rtp`, behind a sender report when the track's is due.
    fn send_packets<'a>(
        &mut self,
        at: usize,
        ntp: u64,
        rtp: u32,
        packets: impl IntoIterator<Item = (&'a [u8], bool)>,
    ) -> Result<(), TransportError> {
        // The first report goes ahead of the first packet: servers time a
        // track's first unit from it, and some drop every packet before it.
        // A due report and the packet it goes ahead of are queued together:
        // a send refused there has queued neither.
        let now = self.now();
        let mut report = None;
        if self.tracks[at].state.report_due(now) {
            report = Some(self.report(at, ntp, rtp)?);
        }
        for (payload, marker) in packets {
            let track = &mut self.tracks[at];
            let header = track.state.next_header(rtp, marker, payload.len());
            track.last_sent = Some((ntp, rtp));
            let channel = track.channels.0;
            let packet = frame(channel, &[header.as_slice(), payload])?;
            match report.take() {
                Some(report) => {
                    self.client
                        .driver
                        .send_media_pair(report, packet, &self.client.cancel)
                        .map_err(|end| self.refusal(end))?;
                    self.queued.note(Queued::Report);
                    self.queued.note(Queued::Media);
                    self.counters
                        .sender_reports_sent
                        .fetch_add(1, Ordering::Relaxed);
                    self.tracks[at].state.mark_reported(now);
                }
                None => self.queue(packet, Queued::Media)?,
            }
            self.counters.packets_sent.fetch_add(1, Ordering::Relaxed);
            self.counters
                .bytes_sent
                .fetch_add((RTP_HEADER_LEN + payload.len()) as u64, Ordering::Relaxed);
        }
        // Every data call hands over at least one packet, so a due report
        // has always gone with one.
        debug_assert!(report.is_none(), "a due sender report had no packet");
        Ok(())
    }

    /// Queue a last sender report for every track that has sent, then
    /// wait until the queue and the connection hold no unsent media. A
    /// paused push sent its reports when it paused.
    fn flush(&mut self) -> Result<(), MediaWaitEnd> {
        if !self.paused {
            for at in 0..self.tracks.len() {
                let Some((ntp, rtp)) = self.tracks[at].last_sent else {
                    continue;
                };
                // A report is a few dozen bytes: it fits a frame.
                let Ok(report) = self.report(at, ntp, rtp) else {
                    continue;
                };
                self.enqueue(report, Queued::Report)?;
                self.counters
                    .sender_reports_sent
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        self.client.driver.drain_media(&self.client.cancel)
    }

    /// `method` with the session's id; any `2xx` is success.
    fn request(&mut self, method: RtspMethod) -> Result<(), RtspError> {
        let uri = self.client.url.render_no_credentials();
        let headers = vec![("session", self.session_id.clone())];
        let resp = self.client.exchange(method, uri, headers)?;
        self.client.expect_2xx(&resp)
    }
}

/// A push announced as [`PushDescription::Mp2t`] under a sender shell.
/// `send_bytes` is [`RtspPush::send_ts`] and `max_payload` is
/// [`PUSH_MP2T_MAX_PAYLOAD`]. A push that announced elementary streams
/// refuses every `send_bytes` with [`TransportError::Broken`].
///
/// `socket_stats` reports `bytes_sent` and `packets_sent` as
/// [`PushStats`] does, and `packets_lost_send` from
/// [`PushStats::cumulative_lost`]; every other field is 0.
impl Transport for RtspPush {
    fn send_bytes(&mut self, msg: &[u8]) -> Result<(), TransportError> {
        self.send_ts(msg)
    }

    fn max_payload(&self) -> usize {
        PUSH_MP2T_MAX_PAYLOAD
    }

    /// False after `close`, after a cancel, and once the session is known
    /// dead.
    fn is_alive(&self) -> bool {
        !self.client.cancel.is_cancelled() && self.is_session_alive()
    }

    /// End the session: queue a last sender report per track, wait for the
    /// queued media to be written (see the type's "Blocking"), send
    /// TEARDOWN with one 500 ms bound over writing it and its reply, then
    /// tell the client's thread to stop without waiting for it. Later
    /// data calls return [`TransportError::Closed`]. A second call does
    /// nothing.
    ///
    /// It returns nothing. What [`RtspPush::close`] would have returned
    /// in its place (the server refused the TEARDOWN or did not answer it,
    /// queued media was lost, the cancel had fired) is kept as the push's
    /// close outcome: take a [`PushStatsHandle`] before the push goes
    /// under a shell and read [`PushStatsHandle::close_outcome`] once the
    /// shell has finished. Whether media was dropped (the wait ended on a
    /// cancel or on the session's end) is also in
    /// [`PushStats::frames_dropped_at_close`], and why the session ended
    /// in [`RtspPush::end_reason`].
    ///
    /// It closes the connection in order, also after a cancel: a shell
    /// that fires the push's cancel itself before it closes the push is not
    /// the caller ending it. The client's 5 s write stall resets it then, and
    /// on Linux and Android the undelivered timeout (see the type's "How it
    /// ends"). A shell whose caller fired the cancel calls
    /// [`Transport::abandon`].
    fn close(&mut self) {
        // A shell fires the push's cancel itself before it closes the push:
        // that is not the caller's.
        self.client.driver.decide_ending(Ending::Close);
        // A second close would queue its reports for a thread that has
        // been told to stop, and wait for it to stop.
        if self.closed {
            return;
        }
        // The end is recorded and the thread told to stop inside the step
        // that ends the session, before `close_with` keeps the outcome: a
        // reader that sees the outcome also sees the end.
        let _ = self.close_with(|client| {
            let torn_down = client.teardown_within(CLOSE_TEARDOWN_BOUND);
            // A TEARDOWN the server accepted has recorded the clean end; any
            // other outcome is the caller ending the session.
            record_end(&client.life.end_reason, EndReason::Cancelled);
            client.driver.stop();
            torn_down
        });
        self.closed = true;
    }

    /// End the session after the caller's cancel: as [`Self::close`], with
    /// the push's cancel fired first so that the TEARDOWN's reply is not
    /// awaited. The TEARDOWN is still written, within 500 ms, so to a server
    /// that reads nothing this takes up to that long. Then the connection is
    /// reset when the kernel still holds bytes of it that it has not sent
    /// (Linux and Android; elsewhere it closes in order). A sending shell
    /// calls it when its caller fired the push's cancel.
    fn abandon(&mut self) {
        self.client.driver.decide_ending(Ending::Abandon);
        self.client.cancel.wake();
        Transport::close(self);
    }

    fn cancel_handle(&self) -> Option<Arc<dyn TransportCancel + Send + Sync>> {
        Some(Arc::new(self.client.cancel.clone()))
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    fn socket_stats(&self) -> Option<SocketStats> {
        if self.closed {
            return None;
        }
        let stats = self.stats();
        // `SocketStats` is `#[non_exhaustive]` in another crate: it can
        // only be built from its default.
        let mut s = SocketStats::default();
        s.bytes_sent = stats.bytes_sent;
        s.packets_sent = stats.packets_sent;
        s.packets_lost_send = u64::from(stats.cumulative_lost);
        Some(s)
    }
}
