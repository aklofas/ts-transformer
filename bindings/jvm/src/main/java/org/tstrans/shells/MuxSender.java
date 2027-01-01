package org.tstrans.shells;

import java.util.Optional;
import org.tstrans.BindingException;
import org.tstrans.MuxException;
import org.tstrans.NativeHandle;
import org.tstrans.NativeLoader;
import org.tstrans.mpegts.AudioStreamHandle;
import org.tstrans.mpegts.DataStreamHandle;
import org.tstrans.mpegts.KlvStreamHandle;
import org.tstrans.mpegts.MuxerConfig;
import org.tstrans.mpegts.SubtitleStreamHandle;
import org.tstrans.mpegts.VideoStreamHandle;

/**
 * Elementary streams in, MPEG-TS out through any transport: owns a {@code Muxer}
 * and a transport. Opened from any transport's URL ({@code srt://}, {@code rtp://},
 * {@code udp://}, {@code tcp://}, {@code tcps://}, {@code rist://}) and a built
 * {@link MuxerConfig}; send elementary streams via the {@code send*} family and
 * the wrapper assembles MPEG-TS packets and sends them in one step. A transport
 * failure throws that transport's exception ({@code SrtException},
 * {@code RtpException}, {@code UdpException}, {@code TcpException},
 * {@code RistException}), each a {@link BindingException}; a muxer failure is a
 * {@link MuxException}.
 *
 * <p>Mirrors {@code tstrans.shells.MuxSender} in tst-py. Wraps
 * {@code tst_pipeline::MuxSender<Box<dyn Transport>>}.
 *
 * <p><b>Thread safety:</b> the underlying Rust shell serialises sends through
 * an internal mutex, so concurrent sends are safe, but for predictable PTS
 * ordering callers typically send from one thread.
 *
 * <p><b>Closing:</b> use try-with-resources or call {@link #close()} explicitly.
 * After close, further calls throw {@code IllegalStateException}.
 *
 * <p><b>Byte-copy posture (JDK 17):</b> every {@code send*} method copies the
 * supplied {@code byte[]} across the JNI boundary; a zero-copy path (FFM
 * {@code MemorySegment}) is JDK-22+ only and will be added in a future release.
 *
 * <pre>{@code
 * MuxerConfig program = MuxerConfig.builder()
 *     .addVideo(0x101, VideoCodec.H264)
 *     .build();
 * try (MuxSender s = MuxSender.open("udp://127.0.0.1:5000", program)) {
 *     s.sendVideo(annexBNal, 0L, true);
 * }
 * }</pre>
 */
public class MuxSender extends NativeHandle {
    static { NativeLoader.load(); }

    /** Wrap a native handle returned by {@link #openHandle(String, MuxerConfig)}. */
    protected MuxSender(long handle) { setHandle(handle); }

    /**
     * Open a {@code MuxSender} on the transport named by {@code url}'s scheme for
     * the single-program configuration {@code programConfig}. The open connects
     * (or binds) before it returns: an {@code srt://} URL must use
     * {@code mode=caller} (the default).
     *
     * @param url           {@code scheme://...} with per-transport query options
     * @param programConfig the muxer program configuration
     * @return a connected {@code MuxSender}
     * @throws IllegalArgumentException if the scheme is not one of the six above
     * @throws BindingException the transport's exception for a malformed URL or a
     *     connect failure
     * @throws MuxException {@code CONFIG_INVALID} if the muxer rejects the
     *     program configuration, before the URL is parsed and without connecting
     */
    public static MuxSender open(String url, MuxerConfig programConfig)
            throws BindingException, MuxException {
        return new MuxSender(openHandle(url, programConfig));
    }

    /**
     * Same as {@link #open(String, MuxerConfig)}, under {@code cancel}: an object
     * already cancelled refuses the open before the program configuration and the
     * URL are looked at, and nothing is dialled. A cancel while an {@code srt://}
     * connect runs ends it (once its address is resolved); another scheme's
     * connect runs to its end. Either way the open then throws {@code CLOSED}
     * and a connection it had made is closed again (see {@link OpenCancel}).
     *
     * @param url           {@code scheme://...} with per-transport query options
     * @param programConfig the muxer program configuration
     * @param cancel        the open's cancel; {@code null} is the same as
     *                      {@link #open(String, MuxerConfig)}
     * @return a connected {@code MuxSender}
     * @throws IllegalArgumentException if the scheme is not one of the six above
     * @throws IllegalStateException if {@code cancel} is closed
     * @throws BindingException as in {@link #open(String, MuxerConfig)}; kind
     *     {@code CLOSED} when {@code cancel} was cancelled by the time the open finished
     * @throws MuxException {@code CONFIG_INVALID} if the muxer rejects the
     *     program configuration
     */
    public static MuxSender open(String url, MuxerConfig programConfig, OpenCancel cancel)
            throws BindingException, MuxException {
        return new MuxSender(openWithConfig(url, programConfig, cancel));
    }

    /**
     * Open the native sender and return its handle, for a subclass's own
     * factory. Same contract as {@link #open(String, MuxerConfig)}.
     *
     * @param url           {@code scheme://...} with per-transport query options
     * @param programConfig the muxer program configuration
     * @return the native handle, to pass to the constructor
     * @throws IllegalArgumentException if the scheme is not supported
     * @throws BindingException the transport's exception
     * @throws MuxException if the muxer rejects the configuration
     */
    protected static long openHandle(String url, MuxerConfig programConfig)
            throws BindingException, MuxException {
        return openWithConfig(url, programConfig, null);
    }

    private static long openWithConfig(String url, MuxerConfig programConfig, OpenCancel cancel)
            throws BindingException, MuxException {
        return nOpen(
            url,
            programConfig.programNumber(), programConfig.pmtPid(), programConfig.pcrPid(),
            programConfig.pcrIntervalMs(), programConfig.pcrLeadMs(),
            programConfig.psiIntervalMs(),
            programConfig.bufferPackets(), programConfig.av1Carriage().code(),
            programConfig.transportStreamId(), programConfig.psiVersionBase(),
            programConfig.streamPids(), programConfig.streamKinds(),
            programConfig.streamCodecs(), programConfig.streamTypeCodes(),
            programConfig.streamCarriesPts(),
            programConfig.dataDescBytes(), programConfig.dataDescLens(), cancel);
    }

    /**
     * Replace the running program with {@code config}'s, in place, and keep sending. The
     * rules are those of {@link org.tstrans.mpegts.Muxer#reconfigure}: streams match by
     * PID; a stream whose PID, stream type and codec are unchanged survives (its handle,
     * its continuity counter and the program's clock carry on); a removed stream's handle
     * is refused by every {@code send*To} with {@code INVALID_USAGE} until a later
     * reconfigure reuses its slot; the next send puts the new PAT and PMT on the wire first,
     * with their versions raised where they changed. The handle getters
     * ({@link #videoHandle()} and its four siblings) return the handles of the
     * configuration in force from the moment this call has returned.
     *
     * <p>A {@link MuxerConfig} also carries the settings that are not the program's
     * ({@code pcrIntervalMs}, {@code pcrLeadMs}, {@code psiIntervalMs},
     * {@code bufferPackets}, {@code av1Carriage}). Each must be the value the sender was
     * opened with: a different one is refused with {@code CONFIG_INVALID} and nothing
     * changes.
     *
     * <p>The call holds the sender as a send does and sends what an earlier refused send
     * left, so it can wait on a slow transport like a send; {@link #close()} from another
     * thread ends that wait as it ends a send's (the call then throws the transport's
     * {@code CLOSED}). After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED} and changes nothing.
     *
     * @param config the new configuration
     * @throws MuxException {@code CONFIG_INVALID} when the config is invalid, a PID in both
     *     configs changed its stream type or codec or moved to another program, the program
     *     kept its number but moved its PMT PID or its PCR PID while the old PCR stream
     *     stays, or a setting that is not the program's differs from the running one; the
     *     sender, its output and its handles are then exactly as they were
     * @throws BindingException the transport's exception when what an earlier send left
     *     cannot be sent (nothing changed), or when the output of this call cannot be
     *     (the new configuration is in force)
     * @throws NullPointerException if {@code config} is {@code null}
     * @throws IllegalStateException if the sender is closed
     */
    public void reconfigure(MuxerConfig config) throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        java.util.Objects.requireNonNull(config, "config");
        nReconfigure(peekHandle(),
            config.programNumber(), config.pmtPid(), config.pcrPid(),
            config.pcrIntervalMs(), config.pcrLeadMs(), config.psiIntervalMs(),
            config.bufferPackets(), config.av1Carriage().code(),
            config.transportStreamId(), config.psiVersionBase(),
            config.streamPids(), config.streamKinds(), config.streamCodecs(),
            config.streamTypeCodes(), config.streamCarriesPts(),
            config.dataDescBytes(), config.dataDescLens());
    }

    // ── Send family — single-stream variants ──────────────────────────────

    /**
     * Send one video access unit onto the lone configured video stream.
     * Annex-B framing for H.264/H.265/H.266; raw OBU stream for AV1.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param nal      the access unit bytes
     * @param pts      90&nbsp;kHz presentation timestamp
     * @param keyFrame whether this access unit is a key frame
     * @throws IllegalStateException if the sender is closed
     * @throws MuxException on muxer/framing failure
     * @throws BindingException on transport failure
     */
    public void sendVideo(byte[] nal, long pts, boolean keyFrame)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendVideo(peekHandle(), nal, pts, keyFrame);
    }

    /**
     * Send one KLV blob onto the lone configured KLV stream. Pass raw KLV LS
     * bytes — for {@code SYNCHRONOUS_METADATA} streams the muxer auto-wraps the
     * AU-cell header; do not pre-wrap.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param klv               raw KLV LS bytes
     * @param pts               90&nbsp;kHz presentation timestamp
     * @param metadataServiceId AU-cell metadata service id (0..=255; default 0)
     * @throws IllegalStateException if the sender is closed
     * @throws IllegalArgumentException if {@code metadataServiceId} is out of 0..=255
     * @throws MuxException on muxer failure
     * @throws BindingException on transport failure
     */
    public void sendKlv(byte[] klv, long pts, int metadataServiceId)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendKlv(peekHandle(), klv, pts, metadataServiceId);
    }

    /**
     * Send one encoded audio frame onto the lone configured audio stream.
     * {@code frames} is one or more pre-framed audio frames concatenated by the
     * caller (ADTS for AAC, MPEG-2 audio frames for MP2).
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param frames the encoded audio bytes
     * @param pts    90&nbsp;kHz presentation timestamp
     * @throws IllegalStateException if the sender is closed
     * @throws MuxException on muxer failure
     * @throws BindingException on transport failure
     */
    public void sendAudio(byte[] frames, long pts) throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendAudio(peekHandle(), frames, pts);
    }

    /**
     * Send one subtitle payload onto the lone configured subtitle stream.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param payload the subtitle access-unit bytes
     * @param pts     90&nbsp;kHz presentation timestamp
     * @throws IllegalStateException if the sender is closed
     * @throws MuxException on muxer failure
     * @throws BindingException on transport failure
     */
    public void sendSubtitle(byte[] payload, long pts) throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        // Native arg order is (handle, pts, payload); reorder here.
        nSendSubtitle(peekHandle(), pts, payload);
    }

    /**
     * Send one private-data payload onto the lone configured data stream.
     * Pass-through: the muxer applies no AU-cell wrap and no framing (UNLIKE
     * {@link #sendKlv}) — {@code data} lands verbatim as the PES payload, and
     * one send produces exactly one PES packet on stream_id {@code 0xBD}
     * ({@code private_stream_1}). {@code pts} is written into the PES header
     * only when the stream was configured with {@code carriesPts = true}, but
     * it ALWAYS drives PSI/PCR pacing.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param data raw payload bytes (caller's framing convention; at most
     *             65527 bytes with PTS, 65532 without)
     * @param pts  90&nbsp;kHz presentation timestamp
     * @throws IllegalStateException if the sender is closed
     * @throws MuxException {@code INPUT_MALFORMED} (payload over the PES
     *     ceiling), or {@code INVALID_USAGE} (zero data streams, or &gt;1 —
     *     ambiguous, use {@link #sendDataTo})
     * @throws BindingException on transport failure
     */
    public void sendData(byte[] data, long pts) throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendData(peekHandle(), data, pts);
    }

    // ── Send family — handle-targeted variants ────────────────────────────

    /**
     * Send one video access unit to a specific configured video stream.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param h        the target stream handle (from {@link #videoHandle()})
     * @param nal      the access unit bytes
     * @param pts      90&nbsp;kHz presentation timestamp
     * @param keyFrame whether this access unit is a key frame
     * @throws IllegalStateException if the sender is closed
     * @throws BindingException {@code CONFIG_INVALID} if the handle is invalid for
     *     this muxer
     * @throws MuxException on muxer/framing failure
     */
    public void sendVideoTo(VideoStreamHandle h, byte[] nal, long pts, boolean keyFrame)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendVideoTo(peekHandle(), h.raw(), nal, pts, keyFrame);
    }

    /**
     * Send one KLV blob to a specific configured KLV stream. Pass raw KLV LS
     * bytes — the muxer auto-wraps the AU-cell header for synchronous-metadata
     * streams; do not pre-wrap.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param h                 the target stream handle (from {@link #klvHandle()})
     * @param klv               raw KLV LS bytes
     * @param pts               90&nbsp;kHz presentation timestamp
     * @param metadataServiceId AU-cell metadata service id (0..=255; default 0)
     * @throws IllegalStateException if the sender is closed
     * @throws IllegalArgumentException if {@code metadataServiceId} is out of 0..=255
     * @throws BindingException {@code CONFIG_INVALID} if the handle is invalid
     * @throws MuxException on muxer failure
     */
    public void sendKlvTo(KlvStreamHandle h, byte[] klv, long pts, int metadataServiceId)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendKlvTo(peekHandle(), h.raw(), klv, pts, metadataServiceId);
    }

    /**
     * Send one encoded audio frame to a specific configured audio stream.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param h      the target stream handle (from {@link #audioHandle()})
     * @param frames the encoded audio bytes
     * @param pts    90&nbsp;kHz presentation timestamp
     * @throws IllegalStateException if the sender is closed
     * @throws BindingException {@code CONFIG_INVALID} if the handle is invalid
     * @throws MuxException on muxer failure
     */
    public void sendAudioTo(AudioStreamHandle h, byte[] frames, long pts)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendAudioTo(peekHandle(), h.raw(), frames, pts);
    }

    /**
     * Send one subtitle payload to a specific configured subtitle stream.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param h       the target stream handle (from {@link #subtitleHandle()})
     * @param payload the subtitle access-unit bytes
     * @param pts     90&nbsp;kHz presentation timestamp
     * @throws IllegalStateException if the sender is closed
     * @throws BindingException {@code CONFIG_INVALID} if the handle is invalid
     * @throws MuxException on muxer failure
     */
    public void sendSubtitleTo(SubtitleStreamHandle h, byte[] payload, long pts)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendSubtitleTo(peekHandle(), h.raw(), pts, payload);
    }

    /**
     * Send one private-data payload to a specific configured data stream. Same
     * pass-through and PTS semantics as {@link #sendData}.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param h    the target stream handle (from {@link #dataHandle()})
     * @param data raw payload bytes (caller's framing convention; at most
     *             65527 bytes with PTS, 65532 without)
     * @param pts  90&nbsp;kHz presentation timestamp
     * @throws IllegalStateException if the sender is closed
     * @throws BindingException {@code CONFIG_INVALID} if the handle is invalid
     * @throws MuxException on muxer failure
     */
    public void sendDataTo(DataStreamHandle h, byte[] data, long pts)
            throws MuxException, BindingException {
        ensureOpen("MuxSender is closed");
        nSendDataTo(peekHandle(), h.raw(), data, pts);
    }

    // ── Handle getters ────────────────────────────────────────────────────
    //
    // Each returns the first handle of its kind in the configuration in force: the
    // one the sender was opened with, or the last one reconfigure() accepted.
    // None of them waits for a send or a reconfigure running on another thread.

    /**
     * First video stream handle of the configuration in force, or
     * {@link Optional#empty()} if it has no video stream. Never waits.
     *
     * @return the first video handle, if any
     * @throws IllegalStateException if the sender is closed
     */
    public Optional<VideoStreamHandle> videoHandle() {
        ensureOpen("MuxSender is closed");
        long raw = nVideoHandle(peekHandle());
        return raw < 0 ? Optional.empty() : Optional.of(VideoStreamHandle.fromRaw(raw));
    }

    /**
     * First KLV stream handle of the configuration in force, or
     * {@link Optional#empty()}. Never waits.
     *
     * @return the first KLV handle, if any
     * @throws IllegalStateException if the sender is closed
     */
    public Optional<KlvStreamHandle> klvHandle() {
        ensureOpen("MuxSender is closed");
        long raw = nKlvHandle(peekHandle());
        return raw < 0 ? Optional.empty() : Optional.of(KlvStreamHandle.fromRaw(raw));
    }

    /**
     * First audio stream handle of the configuration in force, or
     * {@link Optional#empty()}. Never waits.
     *
     * @return the first audio handle, if any
     * @throws IllegalStateException if the sender is closed
     */
    public Optional<AudioStreamHandle> audioHandle() {
        ensureOpen("MuxSender is closed");
        long raw = nAudioHandle(peekHandle());
        return raw < 0 ? Optional.empty() : Optional.of(AudioStreamHandle.fromRaw(raw));
    }

    /**
     * First subtitle stream handle of the configuration in force, or
     * {@link Optional#empty()}. Never waits.
     *
     * @return the first subtitle handle, if any
     * @throws IllegalStateException if the sender is closed
     */
    public Optional<SubtitleStreamHandle> subtitleHandle() {
        ensureOpen("MuxSender is closed");
        long raw = nSubtitleHandle(peekHandle());
        return raw < 0 ? Optional.empty() : Optional.of(SubtitleStreamHandle.fromRaw(raw));
    }

    /**
     * First data stream handle of the configuration in force, or
     * {@link Optional#empty()}. Never waits.
     *
     * @return the first data handle, if any
     * @throws IllegalStateException if the sender is closed
     */
    public Optional<DataStreamHandle> dataHandle() {
        ensureOpen("MuxSender is closed");
        long raw = nDataHandle(peekHandle());
        return raw < 0 ? Optional.empty() : Optional.of(DataStreamHandle.fromRaw(raw));
    }

    // ── Cancellation ──────────────────────────────────────────────────────

    /**
     * Return a shareable cancel handle. Calling {@link CancelHandle#cancel()}
     * wakes a thread parked in any {@code send*} (for example a transport blocked
     * on a full send buffer); that send then throws the transport's exception
     * with kind {@code CLOSED}; the sender is dead afterwards.
     *
     * <p>Safe to call from another thread at any time while the sender is open,
     * including while a send is parked: the cancel target is captured when the
     * sender is opened, so this call never waits for an in-flight native send.
     *
     * @return a new {@link CancelHandle}
     * @throws IllegalStateException if the sender is closed
     */
    public CancelHandle cancelHandle() {
        ensureOpen("MuxSender is closed");
        long ch = nCancelHandle(peekHandle());
        return new CancelHandle(ch);
    }

    // ── Stats + lifecycle ─────────────────────────────────────────────────

    /**
     * Combined {@code (SocketStats, MuxerStats)} snapshot. The socket stats
     * reflect the transport's wire-level counters; the muxer stats reflect
     * the inner muxer's program / packets-emitted totals.
     *
     * @return the combined stats snapshot
     * @throws IllegalStateException if the sender is closed
     */
    public TransportStats stats() {
        ensureOpen("MuxSender is closed");
        return nStats(peekHandle());
    }

    /**
     * Close the sender. Cancels the transport first, so a {@code send*} parked
     * on another thread (for example a transport blocked on a full send
     * buffer) ends with the transport's {@code CLOSED} and this call returns
     * promptly; then best-effort drains any pending bytes and drops the
     * underlying transport. Idempotent — subsequent calls are no-ops. A {@code close()}
     * with nothing parked simply closes. That cancel is not yours: the connection
     * closes in order, and over {@code tcp://} and {@code tcps://} the close waits
     * for the receiver to take what was sent: up to twice the round trip (250 ms
     * to 5 s; 250 ms on Android), counted over {@code tcps://} from the last bytes the kernel took,
     * and 5 s at most in all. After your own {@code cancelHandle().cancel()}, a
     * {@code tcp://} or {@code tcps://} connection is reset instead when bytes the
     * sender wrote have not left the machine; a {@link #finish()} before the cancel
     * keeps the in-order end.
     */
    @Override public void close() { super.close(); }

    /**
     * Drain every byte the muxer still holds to the transport, report the error
     * that says why something was left, then close the transport. Unlike
     * {@link #close()} it sends what is still buffered and reports the loss it can see.
     * The sender is closed either way, so call it once: after a call that threw,
     * every later one throws {@code CLOSED}. After one that
     * succeeded a second is a no-op unless the sender has been cancelled (after
     * a cancel every call throws {@code CLOSED}). A call after
     * {@link #close()} is a no-op too.
     *
     * <p>Unlike {@link #close()} this does NOT cancel first: a {@code send*}
     * parked on another thread holds the sender and {@code finish()} waits
     * behind it — call {@link #close()} instead if that is not wanted. The
     * handle still needs a {@link #close()} afterwards.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included. Over {@code tcp://} and
     * {@code tcps://} it throws {@code BROKEN} when the close could not deliver
     * what was sent (as {@link Sender#finish()}).
     *
     * <p>It throws {@code BROKEN} after a send that threw {@code BROKEN}, and over
     * {@code srt://} it can also do so when the connection was lost before the end,
     * even if the receiver has everything.
     *
     * @throws BindingException with the kind that says why something was left, else
     *     {@code BROKEN} for what the close could not deliver
     */
    public void finish() throws BindingException {
        long h = peekHandle();
        if (h == 0) return;            // already closed: quiet, like a second finish
        nFinish(h);
    }

    /**
     * Return {@code true} while the sender owns a live transport.
     *
     * @return liveness state of the underlying transport
     */
    public boolean isAlive() {
        long h = peekHandle();
        return h != 0 && nIsAlive(h);
    }

    @Override protected void nativeClose(long h) { nClose(h); }

    // --- Natives ---

    private static native long nOpen(String url, int programNumber, int pmtPid, int pcrPid,
        int pcrIntervalMs, int pcrLeadMs, int psiIntervalMs, int bufferPackets, int av1Carriage,
        int transportStreamId, int psiVersionBase,
        int[] streamPids, int[] streamKinds, int[] streamCodecs, int[] streamTypeCodes,
        boolean[] streamCarriesPts,
        byte[] dataDescBytes, int[] dataDescLens, OpenCancel cancel)
        throws BindingException, MuxException;

    private static native void nReconfigure(long handle, int programNumber, int pmtPid,
        int pcrPid, int pcrIntervalMs, int pcrLeadMs, int psiIntervalMs, int bufferPackets,
        int av1Carriage, int transportStreamId, int psiVersionBase,
        int[] streamPids, int[] streamKinds, int[] streamCodecs,
        int[] streamTypeCodes, boolean[] streamCarriesPts, byte[] dataDescBytes,
        int[] dataDescLens) throws MuxException, BindingException;

    private static native void nSendVideo(long handle, byte[] nal, long pts, boolean keyFrame)
        throws MuxException, BindingException;
    private static native void nSendKlv(long handle, byte[] klv, long pts, int metadataServiceId)
        throws MuxException, BindingException;
    private static native void nSendAudio(long handle, byte[] frames, long pts)
        throws MuxException, BindingException;
    private static native void nSendSubtitle(long handle, long pts, byte[] payload)
        throws MuxException, BindingException;
    private static native void nSendData(long handle, byte[] data, long pts)
        throws MuxException, BindingException;

    private static native void nSendVideoTo(long handle, long streamHandleRaw, byte[] nal,
        long pts, boolean keyFrame) throws MuxException, BindingException;
    private static native void nSendKlvTo(long handle, long streamHandleRaw, byte[] klv,
        long pts, int metadataServiceId) throws MuxException, BindingException;
    private static native void nSendAudioTo(long handle, long streamHandleRaw, byte[] frames,
        long pts) throws MuxException, BindingException;
    private static native void nSendSubtitleTo(long handle, long streamHandleRaw, long pts,
        byte[] payload) throws MuxException, BindingException;
    private static native void nSendDataTo(long handle, long streamHandleRaw, byte[] data,
        long pts) throws MuxException, BindingException;

    private static native long nVideoHandle(long handle);
    private static native long nKlvHandle(long handle);
    private static native long nAudioHandle(long handle);
    private static native long nSubtitleHandle(long handle);
    private static native long nDataHandle(long handle);

    private static native TransportStats nStats(long handle);
    private static native long nCancelHandle(long handle);
    private static native void nClose(long handle);
    private static native void nFinish(long handle) throws BindingException;
    private static native boolean nIsAlive(long handle);
}
