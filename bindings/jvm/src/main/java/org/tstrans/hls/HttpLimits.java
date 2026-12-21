package org.tstrans.hls;

/**
 * The bounds the built-in HTTP server holds every client to; pass it to
 * {@link HlsPublisherBuilder#httpLimits(HttpLimits)}. Immutable: start from
 * {@link #defaults()} and change a limit with its {@code with} method, which
 * returns a new value. A limit not changed keeps its default.
 *
 * <p>A value the server cannot run with (a zero cap or timeout, a head limit
 * or send buffer over its most) is refused by {@link HlsPublisherBuilder#build()}
 * as {@code HlsException(INVALID_CONFIG)}.
 */
public final class HttpLimits {
    private static final HttpLimits DEFAULTS =
        new HttpLimits(-1, -1, -1, -1, -1, -1, -1);

    // -1 = the library default.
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

    /** Every limit at its default. */
    public static HttpLimits defaults() { return DEFAULTS; }

    /**
     * Connections served at once, one the server has ended and that still holds its
     * place included (default 256). At the cap a newcomer takes the place of the
     * oldest connection with no request in progress and nothing in the kernel; with
     * none such it is closed at once, with nothing sent.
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
     * (default 30 000 ms).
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
     * while a response is sent is reset.
     *
     * @throws IllegalArgumentException if {@code bytesPerSecond < 0}
     */
    public HttpLimits withMinSendRate(long bytesPerSecond) {
        return new HttpLimits(maxConnections, requestTimeoutMs, writeTimeoutMs,
            nonNegative(bytesPerSecond, "minSendRate"), sendBuffer, maxHeaderBytes, maxHeaders);
    }

    /**
     * Each connection's send buffer in the kernel, in bytes (default 262 144);
     * {@code 0} leaves it to the kernel's own sizing.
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

    long maxConnections() { return maxConnections; }
    long requestTimeoutMs() { return requestTimeoutMs; }
    long writeTimeoutMs() { return writeTimeoutMs; }
    long minSendRate() { return minSendRate; }
    long sendBuffer() { return sendBuffer; }
    long maxHeaderBytes() { return maxHeaderBytes; }
    long maxHeaders() { return maxHeaders; }

    @Override public String toString() { return "HttpLimits(...)"; }
}
