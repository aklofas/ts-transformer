package org.tstrans.hls;

import java.util.Optional;
import org.tstrans.HlsException;
import org.tstrans.MuxException;
import org.tstrans.NativeHandle;
import org.tstrans.NativeLoader;
import org.tstrans.codec.MispTimeKind;
import org.tstrans.codec.MispTimestamp;
import org.tstrans.mpegts.MuxerConfig;

/**
 * Owns a muxer + an {@link HlsPublisher}: push elementary streams, it muxes to
 * MPEG-TS and feeds the HLS sink. Mirrors {@code tstrans.hls.MuxPublisher};
 * wraps {@code tst_pipeline::MuxPublisher<HlsPublisher>}.
 *
 * <p>{@link #withConfigHls} CONSUMES the publisher handle only once the native
 * shell has actually been built (it throws {@link IllegalStateException}
 * afterwards). A rejected program config leaves {@code publisher} fully
 * usable — the handle is read, never claimed, until the native call succeeds.
 * {@link #finishIntoPublisher()} consumes this shell and hands back a fresh
 * {@link HlsPublisher} to {@code finish()} or {@code finishServing()}.
 * {@link #close()} finishes both quietly. A {@code pushVideo} with
 * {@code keyFrame=true} cuts a segment first once the open one has reached the
 * publisher's segment duration.
 *
 * <p>Errors: a muxer rejection is a {@link MuxException}; everything else is an
 * {@link HlsException} (the inner publisher's kind, {@code CLOSED} for a
 * consumed shell, {@code INTERNAL} for a poisoned lock).
 */
public final class MuxPublisher extends NativeHandle {
    static { NativeLoader.load(); }

    private MuxPublisher(long h) { setHandle(h); }

    /**
     * Build from a single-program config and an {@link HlsPublisher}. The
     * publisher is read live (not consumed) going in: a {@link MuxException}
     * from config validation leaves it fully usable, since the native side
     * rejects the config before taking the publisher out of its registry.
     * Should a failure ever occur after the take, the publisher is gone and
     * later calls on it throw {@code IllegalStateException}; today no such
     * failure path exists. Only a successful build claims the Java-side
     * handle.
     *
     * @throws IllegalStateException if {@code publisher} was already consumed/finished
     * @throws MuxException if the muxer rejects the program config
     * @throws HlsException on a publisher-side failure
     */
    public static MuxPublisher withConfigHls(HlsPublisher publisher, MuxerConfig programConfig)
            throws MuxException, HlsException {
        long ph = publisher.liveHandleForShell();
        long h = nWithConfigHls(ph,
            programConfig.programNumber(), programConfig.pmtPid(), programConfig.pcrPid(),
            programConfig.pcrIntervalMs(), programConfig.pcrLeadMs(),
            programConfig.psiIntervalMs(),
            programConfig.bufferPackets(), programConfig.av1Carriage().code(),
            programConfig.transportStreamId(), programConfig.psiVersionBase(),
            programConfig.streamPids(), programConfig.streamKinds(),
            programConfig.streamCodecs(), programConfig.streamTypeCodes(),
            programConfig.streamCarriesPts(),
            programConfig.dataDescBytes(), programConfig.dataDescLens());
        if (h == 0) throw new HlsException(HlsException.Kind.INTERNAL, "nWithConfigHls returned 0 without throwing");
        // Only now — after the native's own registry take has already
        // succeeded — claim the Java-side handle too.
        publisher.consumeHandleForShell();
        return new MuxPublisher(h);
    }

    /**
     * Push one Annex-B access unit. A key frame begins a new segment once the
     * open one has reached the segment duration; without one in time another
     * frame does, before the open segment is 499 ms longer than that. With a
     * stream that starts on a key frame and keeps a steady frame cadence, choose the
     * GOP so that a multiple of it falls into those 499 ms.
     */
    public void pushVideo(byte[] nal, long pts, boolean keyFrame) throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nSendVideo(peekHandle(), nal, pts, keyFrame);
    }

    /**
     * {@link #pushVideo} with an explicit decode timestamp, for a stream whose
     * DTS differs from its PTS. Requires exactly one configured video stream.
     * Segment cuts and pacing follow {@code pts}.
     *
     * @param pts 90&nbsp;kHz presentation timestamp
     * @param dts 90&nbsp;kHz decode timestamp (must be &le; {@code pts}; not enforced)
     * @throws MuxException {@code INVALID_USAGE} when the config does not hold exactly one
     *     video stream, {@code INPUT_MALFORMED} for a non-Annex-B access unit
     */
    public void pushVideoWithDts(byte[] nal, long pts, long dts, boolean keyFrame)
            throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nSendVideoWithDts(peekHandle(), nal, pts, dts, keyFrame);
    }

    /**
     * Push raw KLV LS bytes (the muxer adds the AU-cell header on sync streams).
     * {@code streamIndex} is the metadata service id written into the Metadata AU
     * cell for synchronous carriage; it is ignored for PrivateData and does not
     * select a stream. On a synchronous stream whose descriptors do not declare
     * that service id (the automatic descriptor declares 0) the push is refused
     * and queues nothing.
     *
     * @throws MuxException {@code INVALID_USAGE} when a synchronous stream does not
     *     declare {@code streamIndex} as a metadata service
     */
    public void pushKlv(byte[] klv, long pts, int streamIndex) throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nSendKlv(peekHandle(), klv, pts, streamIndex);
    }

    /** Push pre-framed audio (ADTS for AAC, MPEG-2 audio frames for MP2). */
    public void pushAudio(byte[] frames, long pts) throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nSendAudio(peekHandle(), frames, pts);
    }

    /** Push one subtitle payload. */
    public void pushSubtitle(byte[] payload, long pts) throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nSendSubtitle(peekHandle(), payload, pts);
    }

    /**
     * {@link #pushVideo} with a MISB ST 0604 MISP timestamp SEI spliced in front
     * of the first VCL NAL. Requires exactly one configured video stream (H.264
     * or H.265). {@code misp}'s {@code value} is read as unsigned 64-bit.
     *
     * @throws MuxException {@code INVALID_USAGE} when the config does not hold
     *     exactly one video stream; {@code INPUT_MALFORMED} for a non-Annex-B
     *     access unit or one without a VCL NAL; {@code MISP_TIME} for a
     *     {@link org.tstrans.codec.MispTimeKind#NANO} timestamp on H.264
     */
    public void pushVideoMisp(byte[] nal, long pts, boolean keyFrame, MispTimestamp misp)
            throws MuxException, HlsException {
        java.util.Objects.requireNonNull(misp, "misp");
        ensureOpen("MuxPublisher is closed");
        // The native's MISP kind codes: 0 = micro, 1 = nano.
        int kind = misp.kind() == MispTimeKind.NANO ? 1 : 0;
        nSendVideoMisp(peekHandle(), nal, pts, keyFrame, kind, misp.timeStatus(), misp.value());
    }

    /**
     * Push one payload on the config's single data stream: a PES pass-through,
     * no AU-cell wrap and no framing; {@code pts} is written into the PES header
     * only for a stream added with {@code carriesPts = true}.
     *
     * @throws MuxException {@code INVALID_USAGE} when the config does not hold
     *     exactly one data stream; {@code INPUT_MALFORMED} for a payload too large
     *     for one PES
     */
    public void pushData(byte[] data, long pts) throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nSendData(peekHandle(), data, pts);
    }

    /** Explicit segment-cut hint. */
    public void cutSegment() throws MuxException, HlsException {
        ensureOpen("MuxPublisher is closed");
        nCutSegment(peekHandle());
    }

    /** Consume the shell; returns the owned publisher to finish. */
    public HlsPublisher finishIntoPublisher() throws HlsException {
        long h = consumeHandle();
        if (h == 0) throw new IllegalStateException("MuxPublisher is closed");
        long ph = nFinishIntoPublisher(h);
        if (ph == 0) throw new HlsException(HlsException.Kind.INTERNAL, "nFinishIntoPublisher returned 0 without throwing");
        return new HlsPublisher(ph);
    }

    /**
     * Shell-level stats. Never waits: a push in progress on another thread does not hold
     * this up. A record read while such a push runs may show one counter ahead of
     * another; one read after the push has returned holds all of it.
     *
     * @return the counters now
     * @throws IllegalStateException once the shell is closed or finished
     */
    public MuxPublisherStats stats() {
        ensureOpen("MuxPublisher is closed");
        return nStats(peekHandle());
    }

    /**
     * What the publisher's built-in HTTP server has done since it started; empty when
     * it was built with {@link HlsPublisherBuilder#noServer()}. Never waits: the
     * counters are the server's, read one by one, and none ever decreases. After
     * {@link #finishIntoPublisher()} the returned publisher answers.
     */
    public Optional<HlsServerStats> serverStats() {
        ensureOpen("MuxPublisher is closed");
        return Optional.ofNullable(nServerStats(peekHandle()));
    }

    /**
     * Publisher-side universal stats. Unlike {@link #stats()} this waits for a push in
     * progress on another thread: the publisher's own record lives behind the shell.
     *
     * @return the publisher's record
     * @throws IllegalStateException once the shell is closed or finished
     */
    public PublisherStats publisherStats() {
        ensureOpen("MuxPublisher is closed");
        return nPublisherStats(peekHandle());
    }

    @Override public void close() { super.close(); }

    @Override protected void nativeClose(long h) { nClose(h); }

    @Override public String toString() {
        return peekHandle() == 0 ? "MuxPublisher(finished)" : "MuxPublisher(open)";
    }

    private static native long nWithConfigHls(long publisherHandle, int programNumber, int pmtPid,
        int pcrPid, int pcrIntervalMs, int pcrLeadMs, int psiIntervalMs, int bufferPackets,
        int av1Carriage, int transportStreamId, int psiVersionBase,
        int[] streamPids, int[] streamKinds, int[] streamCodecs, int[] streamTypeCodes,
        boolean[] streamCarriesPts, byte[] dataDescBytes, int[] dataDescLens)
        throws MuxException, HlsException;
    private static native void nSendVideo(long handle, byte[] nal, long pts, boolean keyFrame)
        throws MuxException, HlsException;
    private static native void nSendVideoWithDts(long handle, byte[] nal, long pts, long dts,
        boolean keyFrame) throws MuxException, HlsException;
    private static native void nSendKlv(long handle, byte[] klv, long pts, int streamIndex)
        throws MuxException, HlsException;
    private static native void nSendAudio(long handle, byte[] frames, long pts)
        throws MuxException, HlsException;
    private static native void nSendSubtitle(long handle, byte[] payload, long pts)
        throws MuxException, HlsException;
    private static native void nSendVideoMisp(long handle, byte[] nal, long pts,
        boolean keyFrame, int mispKind, int timeStatus, long value)
        throws MuxException, HlsException;
    private static native void nSendData(long handle, byte[] data, long pts)
        throws MuxException, HlsException;
    private static native void nCutSegment(long handle) throws MuxException, HlsException;
    // Only HlsException is declared: MuxPublisher::finish() in tst-pipeline is
    // infallible today (it cannot drain a muxer, so no Mux(...) path exists
    // here), so mux_publisher_error can only route an HLS-side failure.
    private static native long nFinishIntoPublisher(long handle) throws HlsException;
    private static native MuxPublisherStats nStats(long handle);
    private static native HlsServerStats nServerStats(long handle);
    private static native PublisherStats nPublisherStats(long handle);
    private static native void nClose(long handle);
}
