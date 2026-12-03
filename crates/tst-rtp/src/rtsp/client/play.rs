//! `RtspClient::play` + `RtspClient::pause` + `RTP-Info:` header parsing.

use std::sync::atomic::Ordering;

use crate::error::RtspError;
use crate::rtsp::client::RtspClient;
use crate::rtsp::message::RtspMethod;

/// `RTP-Info:` header from a PLAY response. Tells us the first RTP
/// sequence number and RTP timestamp the server will emit, which
/// callers can use to align demuxer state.
///
/// The header lists one entry per stream. This is the entry whose `url` is
/// the URI of the session's first SETUP, or the header's first entry when
/// none matches.
#[derive(Debug, Clone, Default)]
pub struct RtpInfo {
    pub url: Option<String>,
    pub seq: Option<u16>,
    pub rtptime: Option<u32>,
}

impl RtspClient {
    /// Send PLAY. Returns parsed `RTP-Info:` header (if present) so
    /// caller can align demuxer.
    ///
    /// PLAY goes to the session's aggregate URI, which the last
    /// [`Self::describe`] answer names (see there); without one, to the
    /// request URL.
    ///
    /// # Call order
    ///
    /// Issue PLAY after SETUP (`setup_h264_auto` / `setup_mp2t_auto`) and
    /// before consuming the returned `RtspSession` — via
    /// [`RtspSession::into_h264_receiver`](crate::RtspSession::into_h264_receiver)
    /// on the H.264 path, or
    /// [`RtspSession::into_recv_transport`](crate::RtspSession::into_recv_transport)
    /// on the MPEG-TS-over-RTP path — the server does not start streaming
    /// until it sees PLAY, so converting the session first just leaves
    /// the receiver blocked waiting for data that only starts arriving
    /// once this call runs.
    ///
    /// # Errors
    ///
    /// - `RtspError::BadResponse` with `detail: "PLAY before SETUP"` if
    ///   the client has no active session id.
    /// - `RtspError::Protocol` with code `454` and the server's reason
    ///   phrase, without a request, once the server has expired the session
    ///   (a keepalive ping answered `454`).
    /// - `RtspError::Io` on socket-level failure.
    /// - `RtspError::Protocol` on non-200 server status.
    pub fn play(&mut self) -> Result<RtpInfo, RtspError> {
        let sid = self
            .session_id
            .as_ref()
            .ok_or(RtspError::BadResponse {
                detail: "PLAY before SETUP",
            })?
            .clone();
        self.expired_session()?;
        let uri = self.aggregate_uri();
        // A server may start a new source (SSRC) at every PLAY. One raise
        // per PLAY arms one switch in the MPEG-TS receivers this client
        // handed out (TCP-interleaved, or UDP pinned to the server's
        // address): the first packet of another SSRC is taken at once (on a
        // UDP session only within the window of the `seq=` the reply names
        // for its stream). It comes before the request, because a server's
        // new packets can reach the receiver before this call has read the
        // reply; old-source packets read after it are still handed out.
        let generation = self.play_generation.fetch_add(1, Ordering::Release) + 1;
        let resp = self.exchange(
            RtspMethod::Play,
            uri,
            vec![("session", sid), ("range", "npt=0.000-".to_string())],
        );
        let rtp_info = resp
            .as_ref()
            .ok()
            .filter(|r| r.status == 200)
            .and_then(|r| r.headers.get("rtp-info"));
        // Every UDP session learns what this PLAY named for its stream, a
        // refused PLAY included (it names nothing).
        self.play_seqs
            .retain(|(uri, play_seq)| match play_seq.upgrade() {
                Some(play_seq) => {
                    let seq = rtp_info.and_then(|h| rtp_info_seq_for(h, uri));
                    play_seq.publish(generation, seq);
                    true
                }
                None => false,
            });
        let resp = resp?;
        self.expect_ok(&resp)?;
        Ok(parse_rtp_info(
            resp.headers
                .get("rtp-info")
                .map(|s| s.as_str())
                .unwrap_or(""),
            self.controls.first_setup_uri(),
        ))
    }

    /// Send PAUSE, to the URI PLAY goes to. Stream stops but session
    /// remains valid for a subsequent PLAY.
    ///
    /// # Errors
    ///
    /// - `RtspError::BadResponse` with `detail: "PAUSE before SETUP"`
    ///   if the client has no active session id.
    /// - `RtspError::Protocol` with code `454`, without a request, once
    ///   the server has expired the session (a keepalive ping answered
    ///   `454`).
    /// - `RtspError::Io` on socket-level failure.
    /// - `RtspError::Protocol` on non-200 server status.
    pub fn pause(&mut self) -> Result<(), RtspError> {
        let sid = self
            .session_id
            .as_ref()
            .ok_or(RtspError::BadResponse {
                detail: "PAUSE before SETUP",
            })?
            .clone();
        self.expired_session()?;
        let uri = self.aggregate_uri();
        let resp = self.exchange(RtspMethod::Pause, uri, vec![("session", sid)])?;
        self.expect_ok(&resp)
    }
}

/// Parse an `RTP-Info:` header value: a comma-separated list with one
/// entry per stream, like
/// `url=rtsp://cam/h264/streamid=0;seq=1234;rtptime=5000000`
/// (RFC 2326 §12.33), or with the URI quoted and an `ssrc=` in front of
/// the parameters, `url="rtsp://cam/a" ssrc=0A13C760:seq=1234;rtptime=5`
/// (RFC 7826 §18.45). Returns the entry whose `url` is `setup_uri`
/// (RFC 7826: "this URI MUST be the same as used in the SETUP request for
/// this media stream"), else the first entry.
///
/// One pass over the value: a `,` or a `;` inside double quotes separates
/// nothing.
pub(crate) fn parse_rtp_info(s: &str, setup_uri: Option<&str>) -> RtpInfo {
    let mut first = None;
    for entry in split_outside_quotes(s, ',') {
        let entry = parse_rtp_info_entry(entry);
        if setup_uri.is_some() && entry.url.as_deref() == setup_uri {
            return entry;
        }
        first.get_or_insert(entry);
    }
    first.unwrap_or_default()
}

/// The `seq=` an `RTP-Info` header value names for the stream set up at
/// `setup_uri`: its entry's, or the only entry's when the header has one
/// entry (a server may write the URI in another form); `None` otherwise.
fn rtp_info_seq_for(s: &str, setup_uri: &str) -> Option<u16> {
    let mut entries = split_outside_quotes(s, ',').map(parse_rtp_info_entry);
    let first = entries.next()?;
    if first.url.as_deref() == Some(setup_uri) {
        return first.seq;
    }
    let mut more = false;
    for entry in entries {
        if entry.url.as_deref() == Some(setup_uri) {
            return entry.seq;
        }
        more = true;
    }
    if more { None } else { first.seq }
}

/// One entry of an `RTP-Info` list.
fn parse_rtp_info_entry(entry: &str) -> RtpInfo {
    fn parameter(part: &str, out: &mut RtpInfo) {
        if let Some(v) = part.strip_prefix("seq=") {
            out.seq = v.parse().ok();
        } else if let Some(v) = part.strip_prefix("rtptime=") {
            out.rtptime = v.parse().ok();
        }
    }
    let mut out = RtpInfo::default();
    for part in split_outside_quotes(entry, ';') {
        let part = part.trim();
        let Some(url) = part.strip_prefix("url=") else {
            parameter(part, &mut out);
            continue;
        };
        match url.strip_prefix('"').and_then(|u| u.split_once('"')) {
            // RTSP 2.0: the stream's `ssrc=<hex>:` and its first parameter
            // follow the quoted URI in the same `;`-part.
            Some((url, rest)) => {
                out.url = Some(url.to_string());
                if let Some((_, first)) = rest.split_once(':') {
                    parameter(first.trim(), &mut out);
                }
            }
            None => out.url = Some(url.to_string()),
        }
    }
    out
}

/// The pieces of `s` between each `separator` that is outside double
/// quotes; a quote that is never closed runs to the end.
fn split_outside_quotes(s: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    let mut start = 0;
    let mut ends = s
        .char_indices()
        .chain(std::iter::once((s.len(), separator)));
    std::iter::from_fn(move || {
        for (at, c) in ends.by_ref() {
            if c == '"' {
                quoted = !quoted;
            } else if c == separator && (!quoted || at == s.len()) {
                let piece = &s[start..at];
                start = at + separator.len_utf8();
                return Some(piece);
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rtp_info_full() {
        let s = "url=rtsp://cam/h264/streamid=0;seq=1234;rtptime=5000000";
        let info = parse_rtp_info(s, None);
        assert_eq!(info.seq, Some(1234));
        assert_eq!(info.rtptime, Some(5000000));
        assert_eq!(info.url.as_deref(), Some("rtsp://cam/h264/streamid=0"));
    }

    #[test]
    fn parse_rtp_info_seq_only() {
        let info = parse_rtp_info("seq=42", None);
        assert_eq!(info.seq, Some(42));
        assert!(info.url.is_none());
        assert!(info.rtptime.is_none());
    }

    #[test]
    fn parse_rtp_info_empty() {
        let info = parse_rtp_info("", None);
        assert_eq!(info.seq, None);
    }

    /// What an entry gave: its URI, sequence number and RTP time.
    fn entry(info: RtpInfo) -> (Option<String>, Option<u16>, Option<u32>) {
        (info.url, info.seq, info.rtptime)
    }

    /// RFC 2326 §12.33: `RTP-Info = "RTP-Info" ":" 1#stream-url 1*parameter`,
    /// one entry per stream.
    #[test]
    fn rtp_info_picks_the_entry_for_the_setup_uri() {
        let list =
            "url=rtsp://h/a/trackID=0;seq=1;rtptime=2,url=rtsp://h/a/trackID=1;seq=3;rtptime=4";
        let second = (Some("rtsp://h/a/trackID=1".to_string()), Some(3), Some(4));
        let first = (Some("rtsp://h/a/trackID=0".to_string()), Some(1), Some(2));
        assert_eq!(
            entry(parse_rtp_info(list, Some("rtsp://h/a/trackID=1"))),
            second
        );
        assert_eq!(
            entry(parse_rtp_info(list, Some("rtsp://h/a/trackID=0"))),
            first
        );
        // No entry for the SETUP URI, or no SETUP URI: the first entry.
        assert_eq!(entry(parse_rtp_info(list, Some("rtsp://h/b"))), first);
        assert_eq!(entry(parse_rtp_info(list, None)), first);
        // An entry without a URI is not the one of a session without a
        // SETUP URI: the first entry still is.
        assert_eq!(
            entry(parse_rtp_info("url=rtsp://h/a;seq=1,seq=9", None)),
            (Some("rtsp://h/a".to_string()), Some(1), None)
        );
    }

    /// The `seq=` a UDP session's PLAY switch takes its window from: its own
    /// entry's, or the only entry's; none from a list without its entry.
    #[test]
    fn rtp_info_seq_for_a_stream_is_its_entrys_or_the_only_ones() {
        let list = "url=rtsp://h/a/trackID=0;seq=1,url=rtsp://h/a/trackID=1;seq=3";
        assert_eq!(rtp_info_seq_for(list, "rtsp://h/a/trackID=1"), Some(3));
        assert_eq!(rtp_info_seq_for(list, "rtsp://h/a/trackID=0"), Some(1));
        assert_eq!(rtp_info_seq_for(list, "rtsp://h/b"), None);
        // One entry, whatever URI the server wrote in it.
        assert_eq!(
            rtp_info_seq_for("url=rtsp://h/a;seq=7", "rtsp://h/a/trackID=0"),
            Some(7)
        );
        assert_eq!(
            rtp_info_seq_for("url=rtsp://h/a;rtptime=7", "rtsp://h/a/trackID=0"),
            None
        );
    }

    /// RFC 7826 §18.45 quotes the URI, so a `;` or a `,` inside it separates
    /// nothing, and puts the stream's `ssrc=<hex>:` in front of its
    /// parameters; its example is the last row.
    #[test]
    fn rtp_info_reads_a_quoted_uri_and_the_rtsp_2_0_form() {
        assert_eq!(
            entry(parse_rtp_info("url=\"rtsp://h/a;x=1\";seq=9", None)),
            (Some("rtsp://h/a;x=1".to_string()), Some(9), None)
        );
        let list = "url=\"rtsp://h/a,b;c\";seq=1,url=\"rtsp://h/d\";seq=2;rtptime=7";
        assert_eq!(
            entry(parse_rtp_info(list, Some("rtsp://h/d"))),
            (Some("rtsp://h/d".to_string()), Some(2), Some(7))
        );
        assert_eq!(
            entry(parse_rtp_info(list, None)),
            (Some("rtsp://h/a,b;c".to_string()), Some(1), None)
        );
        let v2 = "url=\"rtsp://example.com/foo/audio\" ssrc=0A13C760:seq=45102;rtptime=12345678,\
                  url=\"rtsp://example.com/foo/video\" ssrc=9A9DE123:seq=30211;rtptime=29567112";
        assert_eq!(
            entry(parse_rtp_info(v2, Some("rtsp://example.com/foo/video"))),
            (
                Some("rtsp://example.com/foo/video".to_string()),
                Some(30211),
                Some(29567112)
            )
        );
        assert_eq!(
            entry(parse_rtp_info(v2, None)),
            (
                Some("rtsp://example.com/foo/audio".to_string()),
                Some(45102),
                Some(12345678)
            )
        );
    }

    #[test]
    fn rtp_info_pieces_split_only_outside_quotes() {
        let pieces = |s| split_outside_quotes(s, ',').collect::<Vec<_>>();
        assert_eq!(pieces(""), [""]);
        assert_eq!(pieces("a"), ["a"]);
        assert_eq!(pieces("a,b,"), ["a", "b", ""]);
        assert_eq!(pieces("\"a,b\",c"), ["\"a,b\"", "c"]);
        // A quote that is never closed runs to the end.
        assert_eq!(pieces("a,\"b,c"), ["a", "\"b,c"]);
    }

    /// A header value is at most the 64 KiB header cap; one of nothing but
    /// separators and quotes is read in one pass.
    #[test]
    fn rtp_info_parsing_is_linear_in_the_header() {
        use std::time::{Duration, Instant};

        use tst_test_helpers::timing::scaled;

        for value in [
            ",".repeat(64 * 1024),
            "\",".repeat(32 * 1024),
            ";\"".repeat(32 * 1024),
            "url=\"".repeat(10 * 1024),
        ] {
            let started = Instant::now();
            let _ = parse_rtp_info(&value, Some("rtsp://h/a"));
            let took = started.elapsed();
            assert!(took < scaled(Duration::from_secs(1)), "{took:?}");
        }
    }
}
