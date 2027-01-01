package org.tstrans.hls;

import org.tstrans.HlsException;

/**
 * The bounds the built-in HTTP server holds every client to; pass it to
 * {@link HlsPublisherBuilder#httpLimits(HttpLimits)}, which replaces all seven.
 * Immutable: start from {@link #defaults()}, or from the limits a builder holds
 * ({@link HlsPublisherBuilder#httpLimits()}, the URL's included), and change a
 * limit with its {@code with} method, which returns a new value:
 *
 * <pre>{@code
 * HlsPublisherBuilder b = HlsPublisher.builder().fromUrl(url);
 * b.httpLimits(b.httpLimits().withMaxConnections(8)); // the URL's other limits kept
 * }</pre>
 *
 * <p>A value the server cannot run with (a zero cap or timeout, a head limit
 * or send buffer over its most) is refused by {@link HlsPublisherBuilder#build()}
 * as {@code HlsException(INVALID_CONFIG)}. Two values with the same limits are
 * {@code equals}.
 */
public final class HttpLimits {
    private static final HttpLimits DEFAULTS = defaultsFromNative();

    private final long maxConnections;
    private final long requestTimeoutMs;
    private final long writeTimeoutMs;
    private final long minSendRate;
    private final long sendBuffer;
    private final long maxHeaderBytes;
    private final long maxHeaders;

    private HttpLimits(long maxConnections, long requestTimeoutMs, long writeTimeoutMs,
        long minSendRate, long sendBuffer, long maxHeaderBytes, long maxHeaders) {
        this.maxConnections = maxConnections;
        this.requestTimeoutMs = requestTimeoutMs;
        this.writeTimeoutMs = writeTimeoutMs;
        this.minSendRate = minSendRate;
        this.sendBuffer = sendBuffer;
        this.maxHeaderBytes = maxHeaderBytes;
        this.maxHeaders = maxHeaders;
    }

    /** The seven values in field order, as {@code HlsPublisher.nHttpLimits} returns them. */
    static HttpLimits fromNative(long[] v) {
        return new HttpLimits(v[0], v[1], v[2], v[3], v[4], v[5], v[6]);
    }

    private static HttpLimits defaultsFromNative() {
        try {
            return fromNative(HlsPublisher.nHttpLimits(null));
        } catch (HlsException e) {
            throw new IllegalStateException("the library's default HTTP limits", e);
        }
    }

    /** Every limit at its default. */
    public static HttpLimits defaults() { return DEFAULTS; }

    /**
     * Connections served at once, one the server has ended and that still holds its
     * place included (default 256). At the cap a newcomer takes the place of an idle
     * connection, which is closed: of the client sources (an IPv4 address or an IPv6
     * /64) with an idle connection, the oldest of the one that holds the most places.
     * Failing that it takes the place of a connection whose client has taken nothing
     * for 3 s (or half the write timeout, when shorter)
     * while the server has bytes for it, which is reset: of the sources with one, the
     * newcomer's own left out, the connection stalled longest of the one that holds
     * the most places. With neither, the newcomer is closed at once, with nothing
     * sent. Behind one NAT or proxy, or on a loopback bind, every client is one source
     * and no newcomer takes a stalled place.
     *
     * @throws IllegalArgumentException if {@code n < 0}
     */
    public HttpLimits withMaxConnections(long n) {
        return new HttpLimits(nonNegative(n, "maxConnections"), requestTimeoutMs, writeTimeoutMs,
            minSendRate, sendBuffer, maxHeaderBytes, maxHeaders);
    }

    /**
     * How long the TLS handshake may take, and then each request head, each on its
     * own (default 10 000 ms). It also ends a keep-alive connection that sends no
     * next request within it.
     *
     * @throws IllegalArgumentException if {@code ms < 0}
     */
    public HttpLimits withRequestTimeoutMs(long ms) {
        return new HttpLimits(maxConnections, nonNegative(ms, "requestTimeoutMs"), writeTimeoutMs,
            minSendRate, sendBuffer, maxHeaderBytes, maxHeaders);
    }

    /**
     * How long a write may make no progress before the connection is reset
     * (default 30 000 ms). A client that reads slowly can take nothing for a
     * second or more at a time, since its kernel may announce new room only in
     * large steps: a value of a second or two can reset a client that is
     * reading. The default is far above that.
     *
     * @throws IllegalArgumentException if {@code ms < 0}
     */
    public HttpLimits withWriteTimeoutMs(long ms) {
        return new HttpLimits(maxConnections, requestTimeoutMs, nonNegative(ms, "writeTimeoutMs"),
            minSendRate, sendBuffer, maxHeaderBytes, maxHeaders);
    }

    /**
     * The slowest a client may take a response, in bytes a second (default 32 768);
     * {@code 0} turns the rule off. A client that takes less over a write timeout
     * is reset, while a response is sent (at the defaults on Linux one of less than about
     * 0.9 MB is not judged then) and, where the server can count what the kernel
     * holds, after the server has ended the connection.
     *
     * @throws IllegalArgumentException if {@code bytesPerSecond < 0}
     */
    public HttpLimits withMinSendRate(long bytesPerSecond) {
        return new HttpLimits(maxConnections, requestTimeoutMs, writeTimeoutMs,
            nonNegative(bytesPerSecond, "minSendRate"), sendBuffer, maxHeaderBytes, maxHeaders);
    }

    /**
     * Each connection's send buffer in the kernel, in bytes (default 262 144);
     * {@code 0} leaves it to the kernel's own sizing, and the server takes a
     * value from 1 to 4 095 as 4 096.
     *
     * @throws IllegalArgumentException if {@code bytes < 0}
     */
    public HttpLimits withSendBuffer(long bytes) {
        return new HttpLimits(maxConnections, requestTimeoutMs, writeTimeoutMs, minSendRate,
            nonNegative(bytes, "sendBuffer"), maxHeaderBytes, maxHeaders);
    }

    /**
     * The largest request head, start line included, in bytes (default 16 384, at
     * most 65 536). A larger one is answered 431 and the connection closed.
     *
     * @throws IllegalArgumentException if {@code bytes < 0}
     */
    public HttpLimits withMaxHeaderBytes(long bytes) {
        return new HttpLimits(maxConnections, requestTimeoutMs, writeTimeoutMs, minSendRate,
            sendBuffer, nonNegative(bytes, "maxHeaderBytes"), maxHeaders);
    }

    /**
     * The most header lines in one request (default 64, at most 1 024). More are
     * answered 431 and the connection closed.
     *
     * @throws IllegalArgumentException if {@code n < 0}
     */
    public HttpLimits withMaxHeaders(long n) {
        return new HttpLimits(maxConnections, requestTimeoutMs, writeTimeoutMs, minSendRate,
            sendBuffer, maxHeaderBytes, nonNegative(n, "maxHeaders"));
    }

    private static long nonNegative(long v, String name) {
        if (v < 0) throw new IllegalArgumentException(name + " must be >= 0");
        return v;
    }

    /** Connections served at once; see {@link #withMaxConnections}. */
    public long maxConnections() { return maxConnections; }

    /** The TLS handshake's, each request head's and the idle time's bound, in ms; see {@link #withRequestTimeoutMs}. */
    public long requestTimeoutMs() { return requestTimeoutMs; }

    /** How long a write may make no progress, in ms; see {@link #withWriteTimeoutMs}. */
    public long writeTimeoutMs() { return writeTimeoutMs; }

    /** The slowest a client may take a response, in bytes a second; see {@link #withMinSendRate}. */
    public long minSendRate() { return minSendRate; }

    /** Each connection's send buffer in the kernel, in bytes; see {@link #withSendBuffer}. */
    public long sendBuffer() { return sendBuffer; }

    /** The largest request head, in bytes; see {@link #withMaxHeaderBytes}. */
    public long maxHeaderBytes() { return maxHeaderBytes; }

    /** The most header lines in one request; see {@link #withMaxHeaders}. */
    public long maxHeaders() { return maxHeaders; }

    @Override public boolean equals(Object o) {
        if (this == o) return true;
        if (!(o instanceof HttpLimits)) return false;
        HttpLimits l = (HttpLimits) o;
        return maxConnections == l.maxConnections && requestTimeoutMs == l.requestTimeoutMs
            && writeTimeoutMs == l.writeTimeoutMs && minSendRate == l.minSendRate
            && sendBuffer == l.sendBuffer && maxHeaderBytes == l.maxHeaderBytes
            && maxHeaders == l.maxHeaders;
    }

    @Override public int hashCode() {
        return java.util.Objects.hash(maxConnections, requestTimeoutMs, writeTimeoutMs, minSendRate,
            sendBuffer, maxHeaderBytes, maxHeaders);
    }

    @Override public String toString() {
        return "HttpLimits(maxConnections=" + maxConnections + ", requestTimeoutMs=" + requestTimeoutMs
            + ", writeTimeoutMs=" + writeTimeoutMs + ", minSendRate=" + minSendRate
            + ", sendBuffer=" + sendBuffer + ", maxHeaderBytes=" + maxHeaderBytes
            + ", maxHeaders=" + maxHeaders + ")";
    }
}
