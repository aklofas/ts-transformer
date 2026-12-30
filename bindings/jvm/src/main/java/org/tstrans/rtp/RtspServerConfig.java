package org.tstrans.rtp;

import java.util.Optional;
import java.util.OptionalInt;
import java.util.OptionalLong;
import org.tstrans.Redact;

/**
 * Configuration for {@link RtspServer#start(RtspServerConfig)}. Mirrors tst-py
 * {@code tstrans.rtp.RtspServerConfig} (a frozen dataclass). Build via
 * {@link #of(String)} (defaults + bind addr) or {@link #builder()}.
 *
 * <p>{@code tlsCert}/{@code tlsKey} are PEM file paths read by the native server at
 * {@link RtspServer#start}; bad paths throw {@link org.tstrans.RtspException} of kind
 * {@code TLS} from {@code start()}. {@link Builder#build} ENFORCES that they are set
 * together (both or neither) and that the bind address carries an explicit
 * {@code rtsps://} scheme. This is no longer the only guard against that
 * misconfiguration — tst-rtp's {@code RtspServer::start()} now refuses a plaintext
 * bind carrying TLS paths too (kind {@code TLS}) — but the build()-time check stays
 * because it throws earlier, with a clearer error, before any native call
 * (mirrors tst-py).
 */
public final class RtspServerConfig {
    private final String bindAddr;
    private final Object auth;            // BasicAuth | DigestAuth | null
    private final int maxSessions;
    private final int maxReaders;   // -1: unset
    private final long sessionTimeoutSecs;
    private final int fanoutCapacity;
    private final long gracefulShutdownDrainMs;
    private final String tlsCert;   // nullable; PEM cert-chain FILE PATH
    private final String tlsKey;    // nullable; PEM private-key FILE PATH
    private final boolean acceptUnregisteredPublishers;
    private final boolean endPublishMountOnPublisherExit;
    private final long publishIdleTimeoutMs;
    private final MountRule defaultMountRule;  // nullable
    private final Boolean allowUdpMedia;       // nullable: decided by the bind's scheme
    private final boolean acceptDigestWithoutQop;
    private final Long undeliveredTimeoutMs;   // nullable: the server's default
    private final Long writeTimeoutMs;         // nullable: the server's default
    private final Long publisherRecvBuffer;    // nullable: the server's default
    private final Long readerSendBuffer;       // nullable: the server's default

    private RtspServerConfig(Builder b) {
        this.bindAddr = b.bindAddr;
        this.auth = b.auth;
        this.maxSessions = b.maxSessions;
        this.maxReaders = b.maxReaders == null ? -1 : b.maxReaders;
        this.sessionTimeoutSecs = b.sessionTimeoutSecs;
        this.fanoutCapacity = b.fanoutCapacity;
        this.gracefulShutdownDrainMs = b.gracefulShutdownDrainMs;
        this.tlsCert = b.tlsCert;
        this.tlsKey = b.tlsKey;
        this.acceptUnregisteredPublishers = b.acceptUnregisteredPublishers;
        this.endPublishMountOnPublisherExit = b.endPublishMountOnPublisherExit;
        this.publishIdleTimeoutMs = b.publishIdleTimeoutMs;
        this.defaultMountRule = b.defaultMountRule;
        this.allowUdpMedia = b.allowUdpMedia;
        this.acceptDigestWithoutQop = b.acceptDigestWithoutQop;
        this.undeliveredTimeoutMs = b.undeliveredTimeoutMs;
        this.writeTimeoutMs = b.writeTimeoutMs;
        this.publisherRecvBuffer = b.publisherRecvBuffer;
        this.readerSendBuffer = b.readerSendBuffer;
    }

    /** Config with the default field set, bound to {@code bindAddr}. */
    public static RtspServerConfig of(String bindAddr) {
        return builder().bindAddr(bindAddr).build();
    }

    public static Builder builder() { return new Builder(); }

    public String bindAddr() { return bindAddr; }

    /** @return the auth credential ({@link BasicAuth} or {@link DigestAuth}), if set. */
    public Optional<Object> auth() { return Optional.ofNullable(auth); }

    public int maxSessions() { return maxSessions; }

    /**
     * The cap on reader sessions at once, if set (see {@link Builder#maxReaders(int)});
     * empty (the default) means no cap besides {@link #maxSessions()}.
     */
    public OptionalInt maxReaders() {
        return maxReaders < 0 ? OptionalInt.empty() : OptionalInt.of(maxReaders);
    }
    public long sessionTimeoutSecs() { return sessionTimeoutSecs; }

    /** The most frames a mount's queue holds for its readers. See {@link Builder#fanoutCapacity(int)}. */
    public int fanoutCapacity() { return fanoutCapacity; }
    public long gracefulShutdownDrainMs() { return gracefulShutdownDrainMs; }

    /** PEM certificate-chain file path for an {@code rtsps://} bind, if set. */
    public Optional<String> tlsCert() { return Optional.ofNullable(tlsCert); }

    /** PEM private-key file path for an {@code rtsps://} bind, if set. */
    public Optional<String> tlsKey() { return Optional.ofNullable(tlsKey); }

    /**
     * Whether an ANNOUNCE to an unregistered path creates a publish mount on demand,
     * handed out by {@link RtspServer#nextPublisher(long)}. Default {@code false}
     * (such an ANNOUNCE answers {@code 404}).
     */
    public boolean acceptUnregisteredPublishers() { return acceptUnregisteredPublishers; }

    /**
     * Server-wide default for publish mounts: whether a mount's receiver ends
     * ({@code END_OF_STREAM}) when a publisher that reached RECORD leaves; a publisher that
     * never recorded does not end it. Default {@code false} (the mount idles for the next
     * publisher). To accept a publisher after the mount ended, remove the mount and add it
     * again; an ended on-demand mount stays in the table, and counts toward the on-demand cap,
     * until it is removed. {@link PublishMountConfig} overrides it per mount;
     * on-demand mounts always follow it.
     */
    public boolean endPublishMountOnPublisherExit() { return endPublishMountOnPublisherExit; }

    /**
     * Milliseconds without media after which a recording publisher's session is ended,
     * timed from RECORD or its last RTP packet; {@code 0} (the default) means unset, so
     * only {@link #sessionTimeoutSecs()} governs. A publisher that has not reached RECORD
     * is never ended by it. A value longer than the session timeout still matters: a
     * publisher that keeps its session alive with RTSP requests while sending no media is
     * ended by this timeout, not the session timeout.
     */
    public long publishIdleTimeoutMs() { return publishIdleTimeoutMs; }

    /**
     * The rule for mount paths no {@link MountRules} entry names, if set. Without one the
     * default is {@link MountPolicy#inherit()} for both directions.
     */
    public Optional<MountRule> defaultMountRule() { return Optional.ofNullable(defaultMountRule); }

    /**
     * Whether sessions may carry media over UDP, if set: a reader's or a publisher's SETUP
     * that offers no TCP-interleaved transport, and multicast mounts. A server that does
     * not allow it answers such a SETUP {@code 461 Unsupported Transport}. Empty (the
     * default) means yes on an {@code rtsp://} bind and NO on an {@code rtsps://} bind, so
     * that an {@code rtsps://} server sends and takes media only inside the TLS connection.
     */
    public Optional<Boolean> allowUdpMedia() { return Optional.ofNullable(allowUdpMedia); }

    /**
     * Whether a Digest answer that carries no {@code qop} is accepted (the RFC 2069 form
     * GStreamer 1.24 sends). Default {@code false}. See {@link
     * Builder#acceptDigestWithoutQop(boolean)}.
     */
    public boolean acceptDigestWithoutQop() { return acceptDigestWithoutQop; }

    /**
     * How long an ended connection may hold bytes its peer has not acknowledged, in
     * milliseconds, if set. See {@link Builder#undeliveredTimeoutMs(long)}.
     */
    public OptionalLong undeliveredTimeoutMs() {
        return undeliveredTimeoutMs == null
            ? OptionalLong.empty() : OptionalLong.of(undeliveredTimeoutMs);
    }

    /**
     * How long a peer may take nothing while a write to it waits, in
     * milliseconds, if set. See {@link Builder#writeTimeoutMs(long)}.
     */
    public OptionalLong writeTimeoutMs() {
        return writeTimeoutMs == null
            ? OptionalLong.empty() : OptionalLong.of(writeTimeoutMs);
    }

    /**
     * The receive buffer of a connection a publisher records over, in bytes, if set. See
     * {@link Builder#publisherRecvBuffer(long)}.
     */
    public OptionalLong publisherRecvBuffer() {
        return publisherRecvBuffer == null
            ? OptionalLong.empty() : OptionalLong.of(publisherRecvBuffer);
    }

    /**
     * The send buffer of a connection a reader plays over, in bytes, if set. See
     * {@link Builder#readerSendBuffer(long)}.
     */
    public OptionalLong readerSendBuffer() {
        return readerSendBuffer == null
            ? OptionalLong.empty() : OptionalLong.of(readerSendBuffer);
    }

    @Override public String toString() {
        return "RtspServerConfig(bindAddr=" + Redact.url(bindAddr)
            + ", auth=" + (auth != null ? "<auth>" : "None")
            + ", maxSessions=" + maxSessions
            + ", maxReaders=" + (maxReaders < 0 ? "None" : Integer.toString(maxReaders))
            + ", sessionTimeoutSecs=" + sessionTimeoutSecs
            + ", fanoutCapacity=" + fanoutCapacity
            + ", gracefulShutdownDrainMs=" + gracefulShutdownDrainMs
            + ", tlsCert=" + (tlsCert != null ? tlsCert : "None")
            + ", tlsKey=" + (tlsKey != null ? tlsKey : "None")
            + ", acceptUnregisteredPublishers=" + acceptUnregisteredPublishers
            + ", endPublishMountOnPublisherExit=" + endPublishMountOnPublisherExit
            + ", publishIdleTimeoutMs=" + publishIdleTimeoutMs
            + ", defaultMountRule=" + (defaultMountRule != null ? defaultMountRule : "None")
            + ", allowUdpMedia=" + (allowUdpMedia != null ? allowUdpMedia : "None")
            + ", acceptDigestWithoutQop=" + acceptDigestWithoutQop
            + ", undeliveredTimeoutMs="
            + (undeliveredTimeoutMs != null ? undeliveredTimeoutMs : "None")
            + ", writeTimeoutMs=" + (writeTimeoutMs != null ? writeTimeoutMs : "None")
            + ", publisherRecvBuffer="
            + (publisherRecvBuffer != null ? publisherRecvBuffer : "None")
            + ", readerSendBuffer="
            + (readerSendBuffer != null ? readerSendBuffer : "None") + ")";
    }

    /** Builder for {@link RtspServerConfig}. Defaults match tst-py. */
    public static final class Builder {
        private String bindAddr = "0.0.0.0:8554";
        private Object auth;
        private int maxSessions = 100;
        private Integer maxReaders;   // null: unset
        private long sessionTimeoutSecs = 60;
        private int fanoutCapacity = 256;
        private long gracefulShutdownDrainMs = 2000;
        private String tlsCert;
        private String tlsKey;
        private boolean acceptUnregisteredPublishers;
        private boolean endPublishMountOnPublisherExit;
        private long publishIdleTimeoutMs;
        private MountRule defaultMountRule;
        private Boolean allowUdpMedia;
        private boolean acceptDigestWithoutQop;
        private Long undeliveredTimeoutMs;
        private Long writeTimeoutMs;
        private Long publisherRecvBuffer;
        private Long readerSendBuffer;

        private Builder() {}

        /**
         * The bind URL, or {@code host:port} (taken as {@code rtsp://}). It says only where
         * to listen: {@link RtspServer#start} refuses one that carries a path other than
         * {@code /}, a query, or a user name or a password.
         */
        public Builder bindAddr(String v) {
            this.bindAddr = java.util.Objects.requireNonNull(v, "bindAddr");
            return this;
        }

        /** @param auth a {@link BasicAuth}, {@link DigestAuth}, or {@code null}. */
        public Builder auth(Object auth) {
            if (auth != null && !(auth instanceof BasicAuth) && !(auth instanceof DigestAuth)) {
                throw new IllegalArgumentException("auth must be BasicAuth, DigestAuth, or null");
            }
            this.auth = auth;
            return this;
        }

        public Builder maxSessions(int v) { this.maxSessions = v; return this; }

        /**
         * Cap on reader sessions at once. A reader holds a slot from its SETUP to the end of
         * its role: its TEARDOWN, a refusal on its own mount or the end of its connection; a
         * reader set up again keeps the one slot it holds. Readers of a multicast mount count;
         * publishers do not. A reader's SETUP over the cap is answered {@code 453 Not Enough
         * Bandwidth} and its connection is closed after the reply (this library's client
         * reports it as {@code RtspException} of kind {@code PROTOCOL}).
         *
         * <p>Unset (the default): no cap besides {@link #maxSessions(int)}. {@code 0}: no
         * readers at all, an ingest-only server. With {@code n} below {@code maxSessions} the
         * difference can never be held by readers, so readers cannot use up every connection
         * of a server that also takes publishers; a cap at or above {@code maxSessions}
         * protects nothing. A connection without a session still holds one of the {@code
         * maxSessions} for up to 30&nbsp;s (on an {@code rtsps://} server up to 30&nbsp;s more
         * before that, for its TLS handshake), so a publisher's connection is not promised.
         *
         * <p><b>Stability: Provisional.</b>
         *
         * @param v the cap, {@code 0} or more ({@link #build()} refuses a negative one)
         */
        public Builder maxReaders(int v) { this.maxReaders = v; return this; }
        /**
         * The session timeout the server advertises, in seconds (default 60). RTCP from a UDP
         * reader or publisher also keeps a session (the rule is the Rust
         * {@code RtspServerBuilder::session_timeout}'s).
         */
        public Builder sessionTimeoutSecs(long v) { this.sessionTimeoutSecs = v; return this; }

        /**
         * How many frames a mount's queue holds for its readers (default 256), rounded up to a
         * power of two. A reader that falls behind by more loses the oldest ones; the muxer is
         * never held back. A frame carries up to 1&nbsp;316 bytes of MPEG-TS, and one push queues
         * all its frames at once: at the default a push of more than about 337&nbsp;kB can cost a
         * reader the first frames of that very push. Set more frames than the largest key frame
         * takes, about 390 for one of 500&nbsp;000 bytes. The queue is allocated whole when a
         * mount is made: 56 bytes a frame (64 on macOS), and up to about 1.4&nbsp;KB a frame
         * while a reader lags. A mount whose publisher sends MPEG-TS can then hold up to
         * 65&nbsp;424 bytes more in all.
         *
         * @param v the number of frames, 1 to 8&nbsp;192; checked at {@link #build()}
         */
        public Builder fanoutCapacity(int v) { this.fanoutCapacity = v; return this; }
        public Builder gracefulShutdownDrainMs(long v) { this.gracefulShutdownDrainMs = v; return this; }

        /** PEM certificate-chain file path ({@code rtsps://} binds). Set with {@link #tlsKey}. */
        public Builder tlsCert(String pemPath) { this.tlsCert = pemPath; return this; }

        /** PEM private-key file path ({@code rtsps://} binds). Set with {@link #tlsCert}. */
        public Builder tlsKey(String pemPath) { this.tlsKey = pemPath; return this; }

        /**
         * Let an ANNOUNCE to an unregistered path create a publish mount on demand
         * (default {@code false}). With it on, anyone who can reach the port, and pass
         * {@link #auth} when it is set, can create mounts. Up to 64 handles wait for
         * {@link RtspServer#nextPublisher(long)} and the server holds up to 256
         * on-demand mounts; an ANNOUNCE past either bound answers {@code 503}. A
         * connected elementary-track publisher can hold about 47 MB at worst, about
         * 4.7 GB at the default {@code maxSessions} of 100, so set {@link #auth} and
         * size {@code maxSessions} before enabling this on a reachable port.
         */
        public Builder acceptUnregisteredPublishers(boolean v) {
            this.acceptUnregisteredPublishers = v;
            return this;
        }

        /**
         * Server-wide default: end a publish mount's receiver when a publisher that
         * reached RECORD leaves, and refuse later publishers on that mount. Default
         * {@code false}. See {@link RtspServerConfig#endPublishMountOnPublisherExit()}.
         */
        public Builder endPublishMountOnPublisherExit(boolean v) {
            this.endPublishMountOnPublisherExit = v;
            return this;
        }

        /**
         * End a recording publisher's session after this many milliseconds without media.
         * {@code 0} (the default) leaves it unset. See {@link
         * RtspServerConfig#publishIdleTimeoutMs()}.
         */
        public Builder publishIdleTimeoutMs(long v) {
            this.publishIdleTimeoutMs = v;
            return this;
        }

        /**
         * The rule for mount paths no {@link MountRules} entry names, in force from the
         * first request (default: {@link MountPolicy#inherit()} for both directions).
         */
        public Builder defaultMountRule(MountRule rule) {
            this.defaultMountRule = rule;
            return this;
        }

        /**
         * Allow or refuse media over UDP: a reader's or a publisher's SETUP that offers no
         * TCP-interleaved transport (refused with {@code 461 Unsupported Transport}), and
         * multicast mounts. Unset, it is allowed on an {@code rtsp://} bind and refused on an
         * {@code rtsps://} bind. {@code allowUdpMedia(true)} on an {@code rtsps://} server
         * restores the behaviour of 0.10.0, in which the media travels unencrypted; {@code
         * allowUdpMedia(false)} makes a plain server TCP-only.
         *
         * <p><b>Stability: Provisional.</b>
         */
        public Builder allowUdpMedia(boolean v) {
            this.allowUdpMedia = v;
            return this;
        }

        /**
         * Accept a Digest answer that carries no {@code qop}: the RFC 2069 form, which
         * GStreamer 1.24's {@code rtspsrc} and {@code rtspclientsink} send. Applies to both
         * Digest schemes, the server's own credential and every mount rule's; the challenge
         * still offers {@code qop="auth"}, and an answer with {@code qop} is checked as
         * before, its nonce count included. Default {@code false}, so such an answer is
         * refused as a downgrade.
         *
         * <p>What is given up, only for a client that sends no {@code qop} and only with this
         * on: replay protection inside one connection. Such an answer has no nonce count, so
         * a captured {@code Authorization} value for one method and URI can be sent again on
         * the same connection while it lives. The nonce is still 128 random bits per TCP
         * connection and is never accepted on another.
         *
         * <p>GStreamer 1.24 authenticates with Basic, or with Digest MD5 under this option,
         * never with Digest SHA-256: it answers a SHA-256 challenge with an MD5 response.
         *
         * <p><b>Stability: Provisional.</b>
         */
        public Builder acceptDigestWithoutQop(boolean v) {
            this.acceptDigestWithoutQop = v;
            return this;
        }

        /**
         * How long an ended connection, a reader's or a publisher's, may hold bytes its peer
         * has not acknowledged; unset, 10&nbsp;s. Counted from the end of the connection, whichever side ended it, and a peer
         * that takes a few bytes now and then does not prolong it. When it has passed the
         * server resets the connection, which discards those bytes, logs one warning and
         * counts it in {@link ServerStats#connectionsResetUndelivered()}. Readers on slow links
         * that are to have the last of the stream after {@link RtspServer#stop()} need a longer
         * one than their last bytes take to arrive; {@code stop()} does not wait for it. At most
         * {@code maxSessions} ended connections are followed at once. For one more, those whose
         * peer has caught up or is gone are let go; if that makes no room, the oldest of the
         * source (IPv4 address, IPv6 /64) with the most is reset before its time and counted.
         * With {@code maxSessions} above 256 the first step waits for the next look at the
         * connections, within about 50&nbsp;ms, so at the limit another can be reset in the
         * place of one whose peer has just caught up.
         *
         * <p>A child process forked by native code while a connection is open or held has a
         * copy of its socket: until it ends or runs another program, the reset is delayed.
         * Linux and Android only: elsewhere the value is checked and has no effect.
         *
         * <p><b>Stability: Provisional.</b>
         *
         * @param v the timeout, 1&nbsp;000 to 60&nbsp;000; checked at {@link #build()}
         */
        public Builder undeliveredTimeoutMs(long v) {
            this.undeliveredTimeoutMs = v;
            return this;
        }

        /**
         * How long a peer, a reader or a publisher, may take nothing while a write to it
         * waits; unset, 30&nbsp;s. It covers every write of the connection: media, replies, the
         * Notice of {@link RtspServer#stop()} and, over {@code rtsps://}, the TLS handshake.
         * When it has passed the server resets the connection, which discards the bytes it
         * holds, logs one warning and counts it in {@link ServerStats#writeTimeouts()}. A
         * connection that waits for nothing, such as one over which no media is sent, is not
         * ended by it. An ended connection has {@link #undeliveredTimeoutMs(long)} instead.
         *
         * <p>On Linux and macOS any byte the peer acknowledges starts the time again, so a slow
         * reader is kept as long as its acknowledgements are less than the timeout apart; on
         * macOS they can be further apart than its reads. Windows gives the server no such
         * count: there the connection is reset when a write has waited and none was taken for
         * this long, and so is that of a peer that reads, but so slowly that the socket takes no
         * write within the timeout.
         *
         * <p>A player that sends {@code PAUSE} keeps its connection under this rule (ffplay
         * 6.1 and GStreamer 1.24 do). mpv 0.37 with its default settings sends none and stops
         * reading: once the buffers between the two are full a write waits, and the timeout
         * later the connection is reset; {@code --cache=yes} puts that off for as long as its
         * cache has room. Raise the timeout for longer pauses; a player that sends nothing while
         * it is paused is also ended by the session timeout ({@link #sessionTimeoutSecs(long)}),
         * which then has to be raised with it.
         *
         * <p><b>Stability: Provisional.</b>
         *
         * @param v the timeout in milliseconds, 1&nbsp;000 to 300&nbsp;000; checked at
         *     {@link #build()}
         */
        public Builder writeTimeoutMs(long v) {
            this.writeTimeoutMs = v;
            return this;
        }

        /**
         * The size of the socket's receive buffer for a connection a publisher records over. It
         * takes effect at the RECORD, when at least one track comes over the connection itself
         * (TCP-interleaved). Until then the connection's receive side is asked at 64&nbsp;KiB, as
         * both sides of every connection are when it is accepted.
         *
         * <p>Unset or 0, the kernel sizes the buffer itself on Linux 5.15 and later. Elsewhere it
         * does not take a buffer back into its own sizing, and the buffer has a fixed size:
         * 1&nbsp;MiB on older Linux, 2&nbsp;MiB on macOS and Windows.
         *
         * <p>A size bounds what one publisher can make the kernel hold, and with it the rate it
         * can send at: about the size for each round trip. It is what is asked of the system:
         * Linux doubles it, after cutting it to {@code net.core.rmem_max}, and macOS cuts it to
         * {@code kern.ipc.maxsockbuf}; on Windows the server sets at most 8&nbsp;388&nbsp;608.
         * The server keeps a size that was cut. In place of one the system refuses it sets
         * 1&nbsp;MiB on Linux and 2&nbsp;MiB elsewhere. It logs one warning of each for this
         * setting, not one a connection.
         *
         * <p><b>Stability: Provisional.</b>
         *
         * @param v the size in bytes, 0 or 65&nbsp;536 to 268&nbsp;435&nbsp;456; checked at
         *     {@link #build()}
         */
        public Builder publisherRecvBuffer(long v) {
            this.publisherRecvBuffer = v;
            return this;
        }

        /**
         * The size of the socket's send buffer for a connection a reader plays over. It takes
         * effect at the PLAY, when the media goes over the connection itself (TCP-interleaved).
         * Until then the connection's send side is asked at 64&nbsp;KiB, as both sides of every
         * connection are when it is accepted.
         *
         * <p>Unset or 0, the kernel sizes the buffer itself on Linux 5.15 and later. Elsewhere it
         * does not take a buffer back into its own sizing, and the buffer has a fixed size:
         * 1&nbsp;MiB on older Linux, 2&nbsp;MiB on macOS and Windows.
         *
         * <p>A size bounds the bytes that wait in the kernel for one reader, and with it the
         * rate the reader can be sent at: about the size for each round trip. It is what is
         * asked of the system: Linux doubles it, after cutting it to {@code net.core.wmem_max},
         * and macOS cuts it to {@code kern.ipc.maxsockbuf}; on Windows the server sets at most
         * 8&nbsp;388&nbsp;608. The server keeps a size that was cut. In place of one the system
         * refuses it sets 1&nbsp;MiB on Linux and 2&nbsp;MiB elsewhere. It logs one warning of
         * each for this setting, not one a connection.
         *
         * <p>What a set size keeps out of the kernel waits in the mount's queue
         * ({@link #fanoutCapacity(int)}), which drops the oldest frames when it is full.
         *
         * <p>The kernel's memory for those bytes can be more than the size. On Linux a
         * connection found to hold more than 256&nbsp;KiB above the largest size the system has
         * reported for its send buffer since the server last set or opened it (Linux reports twice
         * the size asked; a larger size from before counts until a check finds the connection
         * under the new limit) at three checks in a
         * row, each at least a second after the one before, is reset, logged and counted in
         * {@link ServerStats#connectionsResetSendMemory()}; one that ends above that limit is
         * reset at once. This has no setting. macOS and Windows do not report that memory and
         * have no such check.
         *
         * <p>The server sends each frame at once ({@code TCP_NODELAY}) on every connection.
         *
         * <p><b>Stability: Provisional.</b>
         *
         * @param v the size in bytes, 0 or 65&nbsp;536 to 268&nbsp;435&nbsp;456; checked at
         *     {@link #build()}
         */
        public Builder readerSendBuffer(long v) {
            this.readerSendBuffer = v;
            return this;
        }

        public RtspServerConfig build() {
            if (maxSessions <= 0)
                throw new IllegalArgumentException("maxSessions must be > 0; got " + maxSessions);
            if (maxReaders != null && maxReaders < 0)
                throw new IllegalArgumentException("maxReaders must be >= 0; got " + maxReaders);
            if (sessionTimeoutSecs <= 0)
                throw new IllegalArgumentException(
                    "sessionTimeoutSecs must be > 0; got " + sessionTimeoutSecs);
            if (fanoutCapacity < 1 || fanoutCapacity > 8_192)
                throw new IllegalArgumentException(
                    "fanoutCapacity must be between 1 and 8192; got " + fanoutCapacity);
            if (publishIdleTimeoutMs < 0)
                throw new IllegalArgumentException(
                    "publishIdleTimeoutMs must be >= 0; got " + publishIdleTimeoutMs);
            if (undeliveredTimeoutMs != null
                && (undeliveredTimeoutMs < 1_000 || undeliveredTimeoutMs > 60_000))
                throw new IllegalArgumentException(
                    "undeliveredTimeoutMs must be between 1000 and 60000; got "
                        + undeliveredTimeoutMs);
            if (writeTimeoutMs != null && (writeTimeoutMs < 1_000 || writeTimeoutMs > 300_000))
                throw new IllegalArgumentException(
                    "writeTimeoutMs must be between 1000 and 300000; got " + writeTimeoutMs);
            requireBufferSize("publisherRecvBuffer", publisherRecvBuffer);
            requireBufferSize("readerSendBuffer", readerSendBuffer);
            if (gracefulShutdownDrainMs < 0)
                throw new IllegalArgumentException(
                    "gracefulShutdownDrainMs must be >= 0; got " + gracefulShutdownDrainMs);
            if ((tlsCert == null) != (tlsKey == null)) {
                throw new IllegalArgumentException(
                    "tlsCert and tlsKey must be set together (both or neither)");
            }
            if (tlsCert != null && !bindAddr.startsWith("rtsps://")) {
                throw new IllegalArgumentException(
                    "tlsCert/tlsKey require an explicit rtsps:// bind address"
                        + " (got \"" + Redact.url(bindAddr) + "\")");
            }
            return new RtspServerConfig(this);
        }

        private static void requireBufferSize(String name, Long bytes) {
            if (bytes != null && bytes != 0 && (bytes < 65_536 || bytes > 268_435_456))
                throw new IllegalArgumentException(
                    name + " must be 0 or between 65536 and 268435456; got " + bytes);
        }
    }
}
