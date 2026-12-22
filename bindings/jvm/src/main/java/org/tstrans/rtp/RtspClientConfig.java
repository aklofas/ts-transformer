package org.tstrans.rtp;

import java.net.InetAddress;
import java.util.List;
import java.util.Objects;
import java.util.Optional;
import java.util.OptionalInt;
import java.util.OptionalLong;
import java.util.stream.Collectors;
import org.tstrans.Redact;
import org.tstrans.internal.DialAddrs;

/**
 * RTSP client connection configuration. Mirrors tst-py
 * {@code tstrans.rtp.RtspClientConfig} (a frozen dataclass). Build via
 * {@link #of(String)} (all defaults) or {@link #builder(String)}.
 *
 * <p>{@code transportPref} and {@code rtspVersion} override the URL's
 * {@code ?transport=} / {@code ?rtsp_version=} when not at their defaults.
 * {@code tlsRootCertsPem} is read at connect too: a PEM bundle of custom trust
 * anchors for {@code rtsps://} servers with a private CA; see {@link RtspClient}.
 *
 * <p>The keepalive interval, the connect and request timeouts and the user agent are
 * empty until set; empty keeps the client's own default (an interval of half the
 * session timeout the SETUP reply names, 10&nbsp;s for each timeout, {@code tst-rtp/0.1}).
 * They apply to {@link RtspClient#connect}, {@link RtspClient#connectH264} and
 * {@link RtspClient#push} alike.
 *
 * <p>{@code mediaSource} chooses the senders a session over UDP takes its media from (see
 * {@link MediaSource}; default {@link MediaSource#setupReply()}); {@code udpPortRange} is where
 * such a session binds its media ports, unset until set (an even pair the operating system
 * picks); {@code sndbuf} sizes the send buffer of the control connection, unset until set (the
 * system's own); {@code connectTo} gives the addresses to dial, unset until set (the URL's host
 * is resolved); {@code undeliveredTimeoutMs} bounds how long an ended connection holds bytes the
 * server has not acknowledged, unset until set (the client's own 10&nbsp;s).
 */
public final class RtspClientConfig {
    private final String url;
    private final Object auth;            // BasicAuth | DigestAuth | null
    private final TransportPref transportPref;
    private final byte[] tlsRootCertsPem; // nullable; defensively copied
    private final boolean keepalive;
    private final RtspVersion rtspVersion;
    private final Long keepaliveIntervalMs; // null = the client's default
    private final Long connectTimeoutMs;
    private final Long requestTimeoutMs;
    private final String userAgent;
    private final MediaSource mediaSource;
    private final Integer udpPortLow;     // both null = unset
    private final Integer udpPortHigh;
    private final Integer sndbuf;         // null = unset
    private final List<InetAddress> connectTo; // null = unset; immutable
    private final Long undeliveredTimeoutMs; // null = the client's default

    private RtspClientConfig(Builder b) {
        this.url = b.url;
        this.auth = b.auth;
        this.transportPref = b.transportPref;
        this.tlsRootCertsPem = b.tlsRootCertsPem == null ? null : b.tlsRootCertsPem.clone();
        this.keepalive = b.keepalive;
        this.rtspVersion = b.rtspVersion;
        this.keepaliveIntervalMs = b.keepaliveIntervalMs;
        this.connectTimeoutMs = b.connectTimeoutMs;
        this.requestTimeoutMs = b.requestTimeoutMs;
        this.userAgent = b.userAgent;
        this.mediaSource = b.mediaSource;
        this.udpPortLow = b.udpPortLow;
        this.udpPortHigh = b.udpPortHigh;
        this.sndbuf = b.sndbuf;
        this.connectTo = b.connectTo;
        this.undeliveredTimeoutMs = b.undeliveredTimeoutMs;
    }

    /** All-defaults config for {@code url}. */
    public static RtspClientConfig of(String url) { return builder(url).build(); }

    public static Builder builder(String url) { return new Builder(url); }

    public String url() { return url; }

    /** @return the auth credential ({@link BasicAuth} or {@link DigestAuth}), if set. */
    public Optional<Object> auth() { return Optional.ofNullable(auth); }

    public TransportPref transportPref() { return transportPref; }

    /** @return a defensive copy of the PEM bytes, if set. */
    public Optional<byte[]> tlsRootCertsPem() {
        return Optional.ofNullable(tlsRootCertsPem).map(byte[]::clone);
    }

    public boolean keepalive() { return keepalive; }

    public RtspVersion rtspVersion() { return rtspVersion; }

    /** @return the keepalive ping interval in milliseconds, if set. */
    public OptionalLong keepaliveIntervalMs() { return optional(keepaliveIntervalMs); }

    /** @return the connect budget in milliseconds, if set. */
    public OptionalLong connectTimeoutMs() { return optional(connectTimeoutMs); }

    /** @return the per-request deadline in milliseconds, if set. */
    public OptionalLong requestTimeoutMs() { return optional(requestTimeoutMs); }

    /** @return the {@code User-Agent} header value, if set. */
    public Optional<String> userAgent() { return Optional.ofNullable(userAgent); }

    /** @return the senders a session over UDP takes its media from */
    public MediaSource mediaSource() { return mediaSource; }

    /** @return the lowest port of the UDP media port range, if set */
    public OptionalInt udpPortRangeLow() { return optionalInt(udpPortLow); }

    /** @return the highest port of the UDP media port range, if set */
    public OptionalInt udpPortRangeHigh() { return optionalInt(udpPortHigh); }

    /** @return the send buffer (<code>SO_SNDBUF</code>) size of the control connection in bytes, if set */
    public OptionalInt sndbuf() { return optionalInt(sndbuf); }

    /** @return the addresses dialled in place of resolving the URL's host (unmodifiable), if set */
    public Optional<List<InetAddress>> connectTo() { return Optional.ofNullable(connectTo); }

    /** The addresses to dial as the native layer takes them; {@code null} unless set. */
    byte[] connectToBytes() { return connectTo == null ? null : DialAddrs.encode(connectTo); }

    /** @return how long an ended connection may hold undelivered bytes, in milliseconds, if set */
    public OptionalLong undeliveredTimeoutMs() { return optional(undeliveredTimeoutMs); }

    private static OptionalInt optionalInt(Integer v) {
        return v == null ? OptionalInt.empty() : OptionalInt.of(v);
    }

    private static OptionalLong optional(Long v) {
        return v == null ? OptionalLong.empty() : OptionalLong.of(v);
    }

    @Override public String toString() {
        return "RtspClientConfig(url=" + Redact.rtspUrl(url)
            + ", auth=" + (auth != null ? "<auth>" : "None")
            + ", transportPref=" + transportPref
            + ", tlsRootCertsPem=" + (tlsRootCertsPem != null ? "<bytes>" : "None")
            + ", keepalive=" + keepalive
            + ", rtspVersion=" + rtspVersion
            + ", keepaliveIntervalMs=" + (keepaliveIntervalMs != null ? keepaliveIntervalMs : "None")
            + ", connectTimeoutMs=" + (connectTimeoutMs != null ? connectTimeoutMs : "None")
            + ", requestTimeoutMs=" + (requestTimeoutMs != null ? requestTimeoutMs : "None")
            + ", userAgent=" + (userAgent != null ? userAgent : "None")
            + ", mediaSource=" + mediaSource
            + ", udpPortRange=" + (udpPortLow != null ? udpPortLow + "-" + udpPortHigh : "None")
            + ", sndbuf=" + (sndbuf != null ? sndbuf : "None")
            + ", connectTo=" + (connectTo != null
                ? connectTo.stream().map(InetAddress::getHostAddress)
                    .collect(Collectors.joining(", ", "[", "]"))
                : "None")
            + ", undeliveredTimeoutMs="
            + (undeliveredTimeoutMs != null ? undeliveredTimeoutMs : "None") + ")";
    }

    /** Builder for {@link RtspClientConfig}. */
    public static final class Builder {
        private final String url;
        private Object auth;
        private TransportPref transportPref = TransportPref.AUTO;
        private byte[] tlsRootCertsPem;
        private boolean keepalive = true;
        private RtspVersion rtspVersion = RtspVersion.V1_0;
        private Long keepaliveIntervalMs;
        private Long connectTimeoutMs;
        private Long requestTimeoutMs;
        private String userAgent;
        private MediaSource mediaSource = MediaSource.setupReply();
        private Integer udpPortLow;
        private Integer udpPortHigh;
        private Integer sndbuf;
        private List<InetAddress> connectTo;
        private Long undeliveredTimeoutMs;

        private Builder(String url) {
            Objects.requireNonNull(url, "url");
            if (url.isEmpty()) throw new IllegalArgumentException("url must not be empty");
            this.url = url;
        }

        /** @param auth a {@link BasicAuth}, {@link DigestAuth}, or {@code null}. */
        public Builder auth(Object auth) {
            if (auth != null && !(auth instanceof BasicAuth) && !(auth instanceof DigestAuth)) {
                throw new IllegalArgumentException("auth must be BasicAuth, DigestAuth, or null");
            }
            this.auth = auth;
            return this;
        }

        public Builder transportPref(TransportPref p) {
            this.transportPref = Objects.requireNonNull(p); return this;
        }

        public Builder tlsRootCertsPem(byte[] pem) {
            this.tlsRootCertsPem = pem == null ? null : pem.clone(); return this;
        }

        public Builder keepalive(boolean v) { this.keepalive = v; return this; }

        public Builder rtspVersion(RtspVersion v) {
            this.rtspVersion = Objects.requireNonNull(v); return this;
        }

        /**
         * How often the client pings the server (OPTIONS or GET_PARAMETER) to keep the
         * session alive; unset, half the session timeout the SETUP reply names. A server
         * that ends a quiet session sooner than that (mediamtx: 10&nbsp;s for a publisher)
         * needs a shorter one.
         *
         * @param ms the interval, positive; checked at {@link #build()}
         */
        public Builder keepaliveIntervalMs(long ms) { this.keepaliveIntervalMs = ms; return this; }

        /**
         * The connect budget: the TCP connect and, for {@code rtsps://}, the TLS handshake
         * together; unset, 10&nbsp;s. Expiry is {@code RtspException(IO)}.
         *
         * @param ms the budget, positive; checked at {@link #build()}
         */
        public Builder connectTimeoutMs(long ms) { this.connectTimeoutMs = ms; return this; }

        /**
         * How long each request waits for its reply, the write included; unset, 10&nbsp;s.
         * Expiry is {@code RtspException(TIMEOUT)}.
         *
         * @param ms the deadline, positive; checked at {@link #build()}
         */
        public Builder requestTimeoutMs(long ms) { this.requestTimeoutMs = ms; return this; }

        /**
         * The {@code User-Agent} header value; unset, {@code tst-rtp/0.1}. A value holding a
         * control byte (a CR or LF that would start another header) is refused at connect
         * with {@code RtspException(PROTOCOL)}, before anything is written.
         */
        public Builder userAgent(String ua) {
            this.userAgent = Objects.requireNonNull(ua, "userAgent"); return this;
        }

        /**
         * The senders a session over UDP takes its media from; unset,
         * {@link MediaSource#setupReply()}. A session over TCP-interleaved is not affected.
         *
         * @param source the setting
         * @throws NullPointerException if {@code source} is {@code null}
         * @throws IllegalArgumentException for a {@link MediaSource#ip(java.net.InetAddress)} whose
         *     address no datagram can come from (an unspecified, multicast or broadcast
         *     address)
         */
        public Builder mediaSource(MediaSource source) {
            Objects.requireNonNull(source, "mediaSource");
            if (source.code() == 1 && !RtspClient.nIsUsableMediaSource(source.addressBytes())) {
                throw new IllegalArgumentException("mediaSource " + source
                    + " is an address no datagram can come from (unspecified, multicast or broadcast)");
            }
            this.mediaSource = source; return this;
        }

        /**
         * The local ports a session over UDP binds its media sockets in: RTP on an even port
         * {@code p >= lo} and RTCP on {@code p + 1 <= hi}, tried from a random even port of the
         * range, at most 32 times. {@code udpPortRange(5004, 5019)} gives the ports the client
         * used before the setting existed. Unset, an even pair the operating system picks. When
         * no pair of the range is free at SETUP, {@link TransportPref#AUTO} sets up over
         * TCP-interleaved instead and {@link TransportPref#UDP} fails the connect with
         * {@code RtspException(IO)}.
         *
         * @param lo the lowest port, at least 1
         * @param hi the highest port, at most 65535; checked at {@link #build()}
         */
        public Builder udpPortRange(int lo, int hi) {
            this.udpPortLow = lo;
            this.udpPortHigh = hi;
            return this;
        }

        /**
         * The send buffer ({@code SO_SNDBUF}) of the control connection: the client's only TCP
         * connection, which also carries a TCP-interleaved session's media and a push's frames. Set
         * right after the TCP connect and, for {@code rtsps://}, before the TLS handshake. Unset,
         * the system's buffer stays as it is. What a server that stops reading leaves unsent in
         * this machine's kernel is about the buffer the system GRANTS, never "at most the
         * request": Linux caps the request at {@code net.core.wmem_max} and then doubles it (the
         * cap's default is 4&nbsp;194&nbsp;304 on kernels since a 2025 change and 212&nbsp;992 on
         * older ones: under the old cap a request of 262&nbsp;144 holds about 416&nbsp;KiB and a
         * warning is logged at every connect; 131&nbsp;072 holds 256&nbsp;KiB under either); without
         * the setting it sizes the buffer itself, to a few megabytes (about 2.6&nbsp;MB, measured on
         * loopback). A size the system refuses fails the connect with {@code RtspException(IO)}.
         * A UDP session's media sockets are not affected.
         *
         * @param bytes the size, 1 to 256&nbsp;MiB; checked at {@link #build()}
         */
        public Builder sndbuf(int bytes) {
            this.sndbuf = bytes;
            return this;
        }

        /**
         * The addresses to dial, and only these, in place of resolving the URL's host: for a
         * service that dials addresses its users name, the address it checked is then the
         * address dialled. They are dialled in this order at the URL's port, an IPv4-mapped IPv6
         * address over IPv4, and share the one {@code connectTimeoutMs}. The URL's host stays
         * the name in the request URI and, for {@code rtsps://}, the TLS server name and the
         * name the certificate is checked against. A client given addresses resolves no host
         * name a SETUP reply's {@code source=} gives, and a reply that moves the media to a
         * multicast group fails the SETUP with {@code RtspException(UNSUPPORTED_TRANSPORT)}.
         * Unset, the URL's host is resolved.
         *
         * @param addrs the addresses, copied
         * @throws NullPointerException if {@code addrs} or an element is {@code null}
         * @throws IllegalArgumentException for an empty list, for an unspecified, multicast or
         *     broadcast address, and for an IPv6 address with a scope
         */
        public Builder connectTo(List<InetAddress> addrs) {
            List<InetAddress> copy = List.copyOf(Objects.requireNonNull(addrs, "connectTo"));
            RtspClient.nCheckDialAddrs(DialAddrs.encode(copy));
            this.connectTo = copy;
            return this;
        }

        /**
         * How long an ended connection may hold bytes the server has not acknowledged; unset,
         * 10&nbsp;s. It counts from the end of the connection, and a server that takes a few bytes
         * now and then does not prolong it. When it has passed the connection is reset, one
         * warning that names the server's address is logged, and
         * {@link RtspPushStats#undeliveredBytes()} says how many bytes were not acknowledged then
         * (the server may have read some of them): raise it for a slow link. {@code close()} and
         * the other calls do not wait for it. After its first second an ended connection needs one
         * of the process's 64 places, counted as connections and not as bytes, and is reset then
         * when all are taken. A child process forked by native code while
         * the connection is open or held has a copy of the socket: until it ends or runs another
         * program, the reset is delayed. Linux only (and Android): elsewhere the value is checked
         * and has no effect.
         *
         * @param ms the timeout, 1&nbsp;000 to 60&nbsp;000; checked at {@link #build()}
         */
        public Builder undeliveredTimeoutMs(long ms) { this.undeliveredTimeoutMs = ms; return this; }

        /**
         * @throws IllegalArgumentException for an interval or timeout of 0 or below, an
         *     interval together with {@code keepalive(false)}, a {@code udpPortRange} that
         *     holds no even port {@code p >= 1} with {@code p + 1} in it, a {@code sndbuf}
         *     below 1 or above 256&nbsp;MiB, or an {@code undeliveredTimeoutMs} outside
         *     1&nbsp;000 to 60&nbsp;000
         */
        public RtspClientConfig build() {
            positive(keepaliveIntervalMs, "keepaliveIntervalMs");
            positive(connectTimeoutMs, "connectTimeoutMs");
            positive(requestTimeoutMs, "requestTimeoutMs");
            if (keepaliveIntervalMs != null && !keepalive) {
                throw new IllegalArgumentException(
                    "keepaliveIntervalMs is set but keepalive(false) turns the pings off");
            }
            if (udpPortLow != null && !holdsAnEvenPair(udpPortLow, udpPortHigh)) {
                throw new IllegalArgumentException("udpPortRange " + udpPortLow + "-" + udpPortHigh
                    + " holds no even port p >= 1 with p + 1 <= " + udpPortHigh);
            }
            if (sndbuf != null && (sndbuf < 1 || sndbuf > MAX_SNDBUF)) {
                throw new IllegalArgumentException("sndbuf must be between 1 and " + MAX_SNDBUF
                    + " bytes, got " + sndbuf);
            }
            if (undeliveredTimeoutMs != null
                && (undeliveredTimeoutMs < 1_000 || undeliveredTimeoutMs > 60_000)) {
                throw new IllegalArgumentException(
                    "undeliveredTimeoutMs must be between 1000 and 60000, got " + undeliveredTimeoutMs);
            }
            return new RtspClientConfig(this);
        }

        /** The largest send buffer the client's connect takes: 256 MiB. */
        private static final int MAX_SNDBUF = 256 * 1024 * 1024;

        /** The rule the client's connect refuses a port range by. */
        private static boolean holdsAnEvenPair(int lo, int hi) {
            return lo >= 1 && hi <= 65535 && lo + lo % 2 < hi;
        }

        private static void positive(Long v, String name) {
            if (v != null && v <= 0) {
                throw new IllegalArgumentException(name + " must be positive, got " + v);
            }
        }
    }
}
