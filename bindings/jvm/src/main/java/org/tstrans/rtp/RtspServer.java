package org.tstrans.rtp;

import java.net.InetSocketAddress;
import java.util.Optional;
import org.tstrans.MuxException;
import org.tstrans.NativeHandle;
import org.tstrans.NativeLoader;
import org.tstrans.RtspException;
import org.tstrans.internal.NativeAddr;
import org.tstrans.mpegts.MuxerConfig;

/**
 * Sync RTSP server. Construct via {@link #start(RtspServerConfig)}. Mirrors tst-py
 * {@code tstrans.rtp.RtspServer}. The underlying {@code tst_rtp::RtspServer} owns a
 * tokio Runtime for its lifetime, held inside the native box — there is no
 * JNI-side async handling.
 *
 * <p><b>Closing:</b> {@link #close()} performs a graceful stop (a {@code Notice: 5402} ANNOUNCE,
 * a convention of deployed servers and in no RFC, tells active sessions the server is tearing
 * them down) then frees the native
 * server. Use try-with-resources. {@link #stop(long)} is the explicit graceful
 * shutdown; {@link #cancelHandle()} returns a cross-thread hard-cancel. All
 * three ({@code stop()}, {@code close()} and the hard cancel) end publish
 * mounts' receivers (end of stream) and wake a parked {@link #nextPublisher(long)}
 * with {@code CLOSED}; only the hard cancel skips the Notice 5402 teardown and the
 * drain, and a {@code stop()} or {@code close()} after it skips them too. A hard
 * cancel fired while a {@code stop()} or {@code close()} runs shortens that call
 * only by ending the connections the server still reads after their last message: for an
 * end without the Notice, cancel before {@code close()}.
 *
 * <p><b>Publisher role:</b> {@link #addPublishMount(String)}, {@link
 * #nextPublisher(long)} and {@link #removeMount(String)} accept encoders that push
 * into the server with ANNOUNCE / RECORD; see {@link PublishMount}.
 *
 * <p><b>Failure isolation (rare):</b> if an internal panic occurs during a mutating
 * server operation (e.g. {@link #addUnicastMount} / {@link #stop}), the server entry
 * is invalidated and subsequent server calls throw {@link IllegalStateException}.
 * However, {@link MountHandle} objects already returned by a prior
 * {@code addUnicastMount} / {@code addMulticastMount} call are held in a separate
 * registry and are <em>not</em> immediately invalidated: once the server is torn
 * down their next push throws {@code RtspException(CLOSED)}, as after any server end,
 * rather than {@link IllegalStateException}. This is memory-safe. This scenario
 * requires an internal panic mid-mutation, which is rare in normal operation.
 */
public final class RtspServer extends NativeHandle {
    static { NativeLoader.load(); }

    RtspServer(long h) { setHandle(h); }

    /**
     * Build, bind, and start a server from {@code config}.
     *
     * @throws RtspException {@code IO} on bind/start failure, {@code PROTOCOL}
     *     on bind-URL parse failure, {@code TLS} if {@code config.tlsCert()}/{@code
     *     tlsKey()} name a bad PEM path (an {@code rtsps://} bind now works), {@code
     *     CONFIG_INVALID} if the server refuses the default mount rule, the auth realm, an
     *     empty auth user name, a {@link BasicAuth} user name that contains {@code :}
     *     (Basic cannot carry it), a bind address that carries a user name or a
     *     password (set the server's credential with {@link RtspServerConfig.Builder#auth};
     *     the message names neither), or a bind address that carries a path other than
     *     {@code /} or a query (add mounts with the {@code add*Mount} calls and choose UDP
     *     media with {@link RtspServerConfig.Builder#allowUdpMedia})
     * @throws IllegalArgumentException if {@code config.auth()} is set without a realm
     */
    public static RtspServer start(RtspServerConfig config) throws RtspException {
        int authScheme = -1;
        String realm = null, user = null, password = null;
        Object auth = config.auth().orElse(null);
        if (auth instanceof BasicAuth b) {
            authScheme = 0;
            realm = b.realm().orElseThrow(() -> new IllegalArgumentException(
                "server-side BasicAuth requires a realm"));
            user = b.user();
            password = b.password();
        } else if (auth instanceof DigestAuth d) {
            authScheme = (d.algorithm() == DigestAlgorithm.SHA256) ? 2 : 1;
            realm = d.realm().orElseThrow(() -> new IllegalArgumentException(
                "server-side DigestAuth requires a realm"));
            user = d.user();
            password = d.password();
        }
        MountRule dflt = config.defaultMountRule().orElse(null);
        MountPolicy dp = dflt == null ? null : dflt.publish();
        MountPolicy dr = dflt == null ? null : dflt.read();
        long h = nStart(
            config.bindAddr(),
            config.maxSessions(), config.maxReaders().orElse(-1), config.sessionTimeoutSecs(),
            config.fanoutCapacity(), config.gracefulShutdownDrainMs(),
            authScheme, realm, user, password,
            config.tlsCert().orElse(null), config.tlsKey().orElse(null),
            config.acceptUnregisteredPublishers(), config.endPublishMountOnPublisherExit(),
            config.publishIdleTimeoutMs(),
            config.allowUdpMedia().map(b -> b ? 1 : 0).orElse(-1),
            config.acceptDigestWithoutQop(), config.undeliveredTimeoutMs().orElse(0),
            config.writeTimeoutMs().orElse(0), config.publisherRecvBuffer().orElse(0),
            config.readerSendBuffer().orElse(0),
            dflt == null ? -1 : dp.kind(), dflt == null ? 0 : dp.statusCode(),
            dflt == null ? null : dp.usernames(), dflt == null ? null : dp.passwords(),
            dflt == null ? 0 : dr.kind(), dflt == null ? 0 : dr.statusCode(),
            dflt == null ? null : dr.usernames(), dflt == null ? null : dr.passwords());
        if (h == 0) {
            throw new RtspException(RtspException.Kind.SERVER,
                "nStart returned 0 without throwing");
        }
        return new RtspServer(h);
    }

    /**
     * Aggregate server stats snapshot. {@link ServerStats#connectionsResetUndelivered()} can
     * still grow after {@link #stop()}: read it before {@link #close()}. Waits for a
     * {@link #stop()} or {@link #removeMount(String)} in progress on another thread.
     *
     * @throws IllegalStateException if closed.
     */
    public ServerStats stats() { ensureOpen(); return nStats(peekHandle()); }

    /**
     * The bound listener address, with the kernel's port when the config asked for port 0;
     * empty before bind. Waits as {@link #stats()} does.
     *
     * @throws IllegalStateException if closed.
     */
    public Optional<InetSocketAddress> localAddr() {
        ensureOpen();
        return Optional.ofNullable(NativeAddr.decode(nLocalAddr(peekHandle())));
    }

    /**
     * Graceful shutdown: waits up to 500&nbsp;ms for the listening socket to close, sends
     * the Notice 5402 to each active session (up to 1&nbsp;s each), waits for the sessions
     * to end for up to the builder's drain window ({@code gracefulShutdownDrainMs}) plus
     * 500&nbsp;ms, then shuts each session's connection (up to 500&nbsp;ms each).
     * Idempotent. After the hard cancel ({@link #cancelHandle()}) it sends no Notice, waits
     * for no drain and returns once the publish side is closed. A hard cancel fired while
     * this call runs closes the publish side and ends each connection the server still reads
     * after its last message, both within about 100 ms, but does not otherwise shorten the
     * call: the Notice writes, the drain wait and the write-half shutdown of each session's
     * connection do not read it. On an {@code rtsps://} server a connection still in its TLS
     * handshake is not ended by this call: it lives until the handshake ends, at most
     * 30&nbsp;s after it began, or until {@link #close()}.
     */
    public void stop() throws RtspException { ensureOpen(); nStop(peekHandle()); }

    /**
     * {@link #stop()}: {@code drainMs} is ignored, the configured
     * {@code gracefulShutdownDrainMs} governs the wait.
     *
     * @param drainMs ignored
     * @deprecated the argument does nothing; call {@link #stop()}. Removed in 0.12.0.
     */
    @Deprecated(since = "0.11.0", forRemoval = true)
    public void stop(long drainMs) throws RtspException { ensureOpen(); nStop(peekHandle()); }

    /**
     * Register a unicast mount under {@code path}. The returned {@link MountHandle}
     * is the push surface; it is shareable across producer threads.
     *
     * @throws RtspException {@code MOUNT} for an invalid/duplicate mount path; {@code CLOSED}
     *     if the server is stopped
     * @throws MuxException if the muxer rejects {@code programConfig}
     */
    public MountHandle addUnicastMount(String path, MuxerConfig programConfig)
            throws RtspException, MuxException {
        ensureOpen();
        long h = nAddUnicastMount(peekHandle(),
            path,
            programConfig.programNumber(), programConfig.pmtPid(), programConfig.pcrPid(),
            programConfig.pcrIntervalMs(), programConfig.pcrLeadMs(),
            programConfig.psiIntervalMs(),
            programConfig.bufferPackets(), programConfig.av1Carriage().code(),
            programConfig.transportStreamId(), programConfig.psiVersionBase(),
            programConfig.streamPids(), programConfig.streamKinds(),
            programConfig.streamCodecs(), programConfig.streamTypeCodes(),
            programConfig.streamCarriesPts(),
            programConfig.dataDescBytes(), programConfig.dataDescLens());
        if (h == 0) {
            throw new RtspException(RtspException.Kind.MOUNT,
                "nAddUnicastMount returned 0 without throwing");
        }
        return new MountHandle(h);
    }

    /** {@link #addMulticastMount(String, String, int, int, String, MuxerConfig)} with ttl=1, no iface. */
    public MountHandle addMulticastMount(String path, String group, int port,
            MuxerConfig programConfig) throws RtspException, MuxException {
        return addMulticastMount(path, group, port, 1, null, programConfig);
    }

    /**
     * Register a multicast mount. {@code group} is a literal multicast IP; {@code ttl}
     * defaults to 1 (link-local); {@code iface} pins the NIC (for an IPv4 group the IPv4
     * address of a local interface, for an IPv6 group an interface name), or
     * {@code null}. An IPv6 group works on Unix only, with or without {@code iface}. The
     * mount's socket is built by a task the call starts and does not wait for: with an
     * interface the system cannot use, or an IPv6 group off Unix, the call still returns a handle, one
     * error-level log line names the reason, and the mount sends nothing.
     *
     * @throws RtspException {@code MOUNT} for an invalid/duplicate mount path, an invalid
     *     group/address or an {@code iface} that is empty or has a space in it, or on a server that does not allow UDP media ({@link
     *     RtspServerConfig#allowUdpMedia()}: by default an {@code rtsps://} server);
     *     {@code CLOSED} if the server is stopped
     * @throws MuxException if the muxer rejects {@code programConfig}
     */
    public MountHandle addMulticastMount(String path, String group, int port, int ttl,
            String iface, MuxerConfig programConfig) throws RtspException, MuxException {
        ensureOpen();
        long h = nAddMulticastMount(peekHandle(),
            path, group, port, ttl, iface,
            programConfig.programNumber(), programConfig.pmtPid(), programConfig.pcrPid(),
            programConfig.pcrIntervalMs(), programConfig.pcrLeadMs(),
            programConfig.psiIntervalMs(),
            programConfig.bufferPackets(), programConfig.av1Carriage().code(),
            programConfig.transportStreamId(), programConfig.psiVersionBase(),
            programConfig.streamPids(), programConfig.streamKinds(),
            programConfig.streamCodecs(), programConfig.streamTypeCodes(),
            programConfig.streamCarriesPts(),
            programConfig.dataDescBytes(), programConfig.dataDescLens());
        if (h == 0) {
            throw new RtspException(RtspException.Kind.MOUNT,
                "nAddMulticastMount returned 0 without throwing");
        }
        return new MountHandle(h);
    }

    /**
     * Register a publish mount under {@code path}: the server accepts ANNOUNCE /
     * RECORD on it, and the returned {@link PublishMount} hands the received MPEG-TS
     * to the application ({@link PublishMount#intoDemuxReceiver()}) while PLAY
     * readers on the same path are re-served from it.
     *
     * @throws RtspException {@code MOUNT} for an invalid or duplicate path; {@code
     *     CLOSED} if the server is stopped
     */
    public PublishMount addPublishMount(String path) throws RtspException {
        ensureOpen();
        long h = nAddPublishMount(peekHandle(), java.util.Objects.requireNonNull(path, "path"));
        if (h == 0) {
            throw new RtspException(RtspException.Kind.MOUNT,
                "nAddPublishMount returned 0 without throwing");
        }
        return new PublishMount(h);
    }

    /**
     * {@link #addPublishMount(String)} with per-mount {@link PublishMountConfig}; an
     * option left unset follows the server-wide default in {@link RtspServerConfig}.
     *
     * @throws RtspException as {@link #addPublishMount(String)}
     */
    public PublishMount addPublishMount(String path, PublishMountConfig options)
            throws RtspException {
        java.util.Objects.requireNonNull(options, "options");
        ensureOpen();
        int end = options.endOnPublisherExit().map(b -> b ? 1 : 0).orElse(-1);
        long h = nAddPublishMountWith(peekHandle(),
            java.util.Objects.requireNonNull(path, "path"), end);
        if (h == 0) {
            throw new RtspException(RtspException.Kind.MOUNT,
                "nAddPublishMountWith returned 0 without throwing");
        }
        return new PublishMount(h);
    }

    /**
     * Wait up to {@code timeoutMs} for the next publish mount an ANNOUNCE created on
     * demand ({@link RtspServerConfig#acceptUnregisteredPublishers()}). The
     * announcing publisher already holds the returned mount. Mounts come out in
     * ANNOUNCE order, each to exactly one caller.
     *
     * <p>Returns empty when the timeout passes, and always does when on-demand
     * publishers are off. The wait holds no lock on this object: {@link #stats()},
     * {@link #close()} and every other method answer while it is parked, and {@link
     * #stop()} or {@link #close()} from another thread wakes it with {@code CLOSED}.
     *
     * <p>Concurrent callers are served one at a time, so a call made while another
     * waits can return later than its own {@code timeoutMs}. The returned mount can
     * already have been removed by {@link #removeMount(String)} while it waited in
     * the queue: its receiver then reads end of stream at once; treat it as expired.
     *
     * @param timeoutMs how long to wait, in milliseconds ({@code 0} polls)
     * @throws IllegalArgumentException if {@code timeoutMs} is negative
     * @throws RtspException {@code CLOSED} once the server has stopped, including
     *     while this call waited
     */
    public Optional<PublishMount> nextPublisher(long timeoutMs) throws RtspException {
        if (timeoutMs < 0) {
            throw new IllegalArgumentException("timeoutMs must be >= 0; got " + timeoutMs);
        }
        ensureOpen();
        long h = nNextPublisher(peekHandle(), timeoutMs);
        return h == 0 ? Optional.empty() : Optional.of(new PublishMount(h));
    }

    /**
     * Remove the mount at {@code path}, of any kind, and free the path. A publish
     * mount's publisher is sent the RTSP Notice 5402 and disconnected, and its
     * {@link org.tstrans.shells.DemuxReceiver} reads end of stream ({@code recvEvent()} returns {@code
     * null}); the {@link PublishMount} stays usable for {@code stats()}. A local
     * mount is closed: its kept {@link MountHandle}'s pushes and {@code flush()} throw
     * {@code RtspException(CLOSED)} (its getters still answer), and a multicast mount
     * stops sending to its group. The mount's readers end with their sessions; a
     * connection that has set up another mount by the time its turn comes, or whose
     * session has ended, is left alone. A connection whose Notice was begun and
     * could not be finished is ended even when it has left the mount meanwhile. A reader
     * whose SETUP completed while this call ran receives nothing further; it ends at its
     * TEARDOWN, at its session timeout (which its keepalives postpone), or at its next PLAY,
     * which is answered 404 and ends its session, also when a mount has been added at the path again. This is
     * also how idle on-demand mounts are removed: they stay registered after their
     * publisher leaves. Blocks for the Notice writes (at most 1 s per session), and
     * other calls on this server object wait behind it meanwhile, as they do behind
     * {@link #stop()}.
     *
     * @throws RtspException {@code MOUNT} when no mount is registered at {@code
     *     path}; {@code CLOSED} if the server is stopped
     */
    public void removeMount(String path) throws RtspException {
        ensureOpen();
        nRemoveMount(peekHandle(), java.util.Objects.requireNonNull(path, "path"));
    }

    /**
     * The live per-path rules table. Every call returns a new handle to the same table;
     * close each one you open. The handle outlives this server: after {@link #stop()} its
     * edits throw {@code CLOSED}.
     *
     * @throws IllegalStateException if closed
     */
    public MountRules mountRules() {
        ensureOpen();
        long h = nMountRules(peekHandle());
        if (h == 0) throw new IllegalStateException("RtspServer is closed");
        return new MountRules(h);
    }

    /**
     * Cross-thread hard-cancel handle. Take it before the server has to end, right after
     * {@link #start(RtspServerConfig)} for one: this call waits for a {@link #stop()} or
     * {@link #removeMount(String)} in progress on another thread, so a handle asked for then
     * comes too late to cancel it. {@link RtspServerCancelHandle#cancel()} itself never waits.
     *
     * @throws IllegalStateException if closed, which includes a {@link #close()} that
     *     has begun on another thread: take the handle before {@code close()} to cancel
     *     with it
     */
    public RtspServerCancelHandle cancelHandle() {
        ensureOpen();
        long h = nCancelHandle(peekHandle());
        if (h == 0) throw new IllegalStateException("RtspServer is closed");
        return new RtspServerCancelHandle(h);
    }

    /**
     * Graceful stop (best-effort, errors ignored), then free the native server.
     * Idempotent. The stop is {@link #stop()}'s: the Notice 5402 to every session,
     * then the configured drain, so {@code close()} takes as long as {@code stop()}
     * (the {@code gracefulShutdownDrainMs} window plus its fixed and per-session bounds),
     * and up to 5&nbsp;s more for the native runtime to shut down. It
     * ends every publish mount's receiver (end of stream) and wakes a parked {@link
     * #nextPublisher(long)} with {@code CLOSED}. After the hard cancel ({@link
     * #cancelHandle()}) it sends no Notice and waits for no drain. If another thread
     * is inside a call on this server, such as {@link #stop()} or {@link
     * #removeMount(String)}, {@code close()} first waits for it to return; a parked
     * {@link #nextPublisher(long)} does not hold it up. A hard cancel fired while
     * {@code close()} runs shortens it only as it shortens {@link #stop()}; for an end
     * without the Notice and the drain, cancel before {@code close()}, with a handle
     * taken before it ({@link #cancelHandle()} throws once {@code close()} has begun).
     * A second {@code close()} made while the first runs returns at once, before the
     * first has finished.
     */
    @Override public void close() { super.close(); }

    // Package-private: preserves the accessibility level expected by same-package tests
    // (RtspPanicPoisoningTest calls this before routing panics through mutating natives).
    void ensureOpen() { ensureOpen("RtspServer is closed"); }

    /**
     * Test-only: the raw native handle, for routing a panic through the real
     * {@code REGISTRY_SERVER} in {@code RtspPanicPoisoningTest} (proves the server
     * mutators are wired to {@code with_server_poisoning}). Package-private;
     * the panic probes live in {@code org.tstrans.internal} and are built only
     * under the {@code jni-test-hooks} feature.
     */
    long nativeHandleForTest() { return peekHandle(); }

    @Override protected void nativeClose(long h) { nClose(h); }

    private static native long nStart(String bindAddr, long maxSessions, long maxReaders,
        long sessionTimeoutSecs,
        long fanoutCapacity, long gracefulShutdownDrainMs, int authScheme, String authRealm,
        String authUser, String authPassword, String tlsCert, String tlsKey,
        boolean acceptUnregisteredPublishers, boolean endPublishMountOnPublisherExit,
        long publishIdleTimeoutMs, int allowUdpMedia, boolean acceptDigestWithoutQop,
        long undeliveredTimeoutMs, long writeTimeoutMs, long publisherRecvBuffer,
        long readerSendBuffer,
        int defPubKind, int defPubStatus, String[] defPubUsers, String[] defPubPasswords,
        int defReadKind, int defReadStatus, String[] defReadUsers, String[] defReadPasswords)
        throws RtspException;
    private static native long nMountRules(long handle);
    private static native ServerStats nStats(long handle);
    private static native byte[] nLocalAddr(long handle);
    private static native void nStop(long handle) throws RtspException;
    private static native long nCancelHandle(long handle);
    private static native long nAddPublishMount(long serverHandle, String path)
        throws RtspException;
    private static native long nAddPublishMountWith(long serverHandle, String path,
        int endOnPublisherExit) throws RtspException;
    private static native long nNextPublisher(long serverHandle, long timeoutMs)
        throws RtspException;
    private static native void nRemoveMount(long serverHandle, String path)
        throws RtspException;
    private static native void nClose(long handle);
    private static native long nAddUnicastMount(long serverHandle, String path,
        int programNumber, int pmtPid, int pcrPid, int pcrIntervalMs, int pcrLeadMs,
        int psiIntervalMs, int bufferPackets, int av1Carriage, int transportStreamId,
        int psiVersionBase, int[] streamPids, int[] streamKinds,
        int[] streamCodecs, int[] streamTypeCodes, boolean[] streamCarriesPts,
        byte[] dataDescBytes, int[] dataDescLens)
        throws RtspException, MuxException;
    private static native long nAddMulticastMount(long serverHandle, String path, String group,
        int port, int ttl, String iface, int programNumber, int pmtPid, int pcrPid,
        int pcrIntervalMs, int pcrLeadMs, int psiIntervalMs, int bufferPackets, int av1Carriage,
        int transportStreamId, int psiVersionBase,
        int[] streamPids, int[] streamKinds, int[] streamCodecs, int[] streamTypeCodes,
        boolean[] streamCarriesPts,
        byte[] dataDescBytes, int[] dataDescLens) throws RtspException, MuxException;
}
