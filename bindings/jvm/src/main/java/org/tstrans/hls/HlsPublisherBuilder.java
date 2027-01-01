package org.tstrans.hls;

import java.util.Objects;
import org.tstrans.HlsException;

/**
 * Builder for {@link HlsPublisher}. Pure Java: setters accumulate, {@link #build()}
 * makes one native call. {@link #fromUrl(String)} seeds the native builder from
 * an {@code hls://} / {@code hlss://} URL first. For the HTTP limits the later call
 * wins, as in Python and C: a later {@code fromUrl} replaces limits set with
 * {@link #httpLimits(HttpLimits)} before it. Every other setter overlays the URL
 * whatever the call order on the Java side.
 */
public final class HlsPublisherBuilder {
    private String url;
    private String bind;
    private String outputDir;
    private long segmentDurationMs;      // 0 = unset
    private long maxSegmentDurationMs;   // 0 = unset (library default)
    private int playlistWindow = -1;     // -1 = unset
    private HlsMode mode;                // null = unset
    private String authUser;
    private String authPass;
    private String corsOrigin;           // null = unset
    private String tlsCert;
    private String tlsKey;
    private boolean noServer;
    private HttpLimits httpLimits; // null = unset

    HlsPublisherBuilder() {}

    /**
     * HTTP server bind address, e.g. {@code "127.0.0.1:0"} for a kernel-picked port.
     * If not called, the library binds {@code 127.0.0.1:8080}; a second publisher
     * in the same process then fails with {@code BIND_FAILED}. Ignored after
     * {@link #noServer()}.
     */
    public HlsPublisherBuilder bind(String addr) { this.bind = Objects.requireNonNull(addr, "addr"); return this; }

    /**
     * Files-only mode: write segments and the playlist, start no HTTP server.
     * {@link #bind}, {@link #basicAuth}, {@link #corsOrigin} and {@link #enableTls}
     * are then accepted and ignored, {@link HlsPublisher#localAddr()} is empty and
     * {@link HlsPublisher#finishServing()} throws {@code INVALID_CONFIG}.
     */
    public HlsPublisherBuilder noServer() { this.noServer = true; return this; }

    /**
     * Directory for {@code .ts} segments and {@code playlist.m3u8}. Give each
     * publisher its own: {@link #build()} first deletes every
     * {@code segment_*.ts} and the {@code playlist.m3u8} already in it, also
     * when it then throws {@code BIND_FAILED}.
     */
    public HlsPublisherBuilder outputDir(String path) { this.outputDir = Objects.requireNonNull(path, "path"); return this; }

    /**
     * The target length of a segment, in milliseconds; the playlist
     * advertises {@code ceil} of it as {@code #EXT-X-TARGETDURATION}. A
     * {@link MuxPublisher} cuts on the first key frame at or after it, or
     * without one before the segment is 499 ms longer.
     * {@link #build()} refuses less than 500 ms.
     *
     * @throws IllegalArgumentException if {@code ms <= 0}
     */
    public HlsPublisherBuilder segmentDurationMs(long ms) {
        if (ms <= 0) throw new IllegalArgumentException("segmentDurationMs must be > 0");
        this.segmentDurationMs = ms;
        return this;
    }

    /**
     * The wall-clock age, in milliseconds, at which a segment of a raw relay
     * whose caller cuts by itself is cut without it, counted in
     * {@link HlsStats#forcedCuts()}. Not used by a mux publisher, where a
     * value other than the default logs one warning at the first video access
     * unit (none on a stream without video), nor before the relay's first
     * explicit cut. {@code 0} leaves the library default
     * ({@code 2 × segmentDuration}); it does not reset an earlier non-zero
     * value.
     *
     * @throws IllegalArgumentException if {@code ms < 0}
     */
    public HlsPublisherBuilder maxSegmentDurationMs(long ms) {
        if (ms < 0) throw new IllegalArgumentException("maxSegmentDurationMs must be >= 0");
        if (ms != 0) this.maxSegmentDurationMs = ms;
        return this;
    }

    /**
     * Segments visible in a LIVE playlist.
     *
     * @throws IllegalArgumentException if {@code n < 0}
     */
    public HlsPublisherBuilder playlistWindow(int n) {
        if (n < 0) throw new IllegalArgumentException("playlistWindow must be >= 0");
        this.playlistWindow = n;
        return this;
    }

    /** Playlist mode. */
    public HlsPublisherBuilder mode(HlsMode mode) { this.mode = Objects.requireNonNull(mode, "mode"); return this; }

    /** HTTP Basic auth. A refused pair leaves the earlier one in place. */
    public HlsPublisherBuilder basicAuth(String user, String password) {
        Objects.requireNonNull(user, "user");
        Objects.requireNonNull(password, "password");
        this.authUser = user;
        this.authPass = password;
        return this;
    }

    /**
     * Let pages of another web origin read the playlist and the segments (CORS).
     * Not called, the server sends no CORS header. A browser's preflight is
     * answered before auth; every other request still needs the credentials of
     * {@link #basicAuth}. Text that is no origin is refused by {@link #build()}
     * with {@code INVALID_CONFIG}, unless {@link #noServer()} was called: it is
     * ignored then.
     *
     * @param origin {@code "*"}, or one origin such as {@code "https://ui.example"}
     *     with no path and no trailing slash, written as the browser sends it
     */
    public HlsPublisherBuilder corsOrigin(String origin) {
        this.corsOrigin = Objects.requireNonNull(origin, "origin");
        return this;
    }

    /** HTTPS with PEM cert + key file paths. A refused pair leaves the earlier one in place. */
    public HlsPublisherBuilder enableTls(String certPath, String keyPath) {
        Objects.requireNonNull(certPath, "certPath");
        Objects.requireNonNull(keyPath, "keyPath");
        this.tlsCert = certPath;
        this.tlsKey = keyPath;
        return this;
    }

    /**
     * The bounds the built-in HTTP server holds every client to. Replaces all seven, as
     * {@code tst_hls::HlsPublisherBuilder::http_limits} does, those the
     * {@link #fromUrl(String) URL} named included; a later {@code fromUrl} replaces them
     * in turn. To change one and keep the others, start from the limits in effect:
     * {@code b.httpLimits(b.httpLimits().withMaxConnections(8))}.
     */
    public HlsPublisherBuilder httpLimits(HttpLimits limits) {
        this.httpLimits = Objects.requireNonNull(limits, "limits");
        return this;
    }

    /**
     * The HTTP limits this builder holds now: those last set with
     * {@link #httpLimits(HttpLimits)}, else the {@link #fromUrl(String) URL}'s (its
     * limit keys over the defaults), else {@link HttpLimits#defaults()}.
     *
     * @throws HlsException {@code URL} when the URL set with {@link #fromUrl(String)}
     *     does not parse, as {@link #build()} would
     */
    public HttpLimits httpLimits() throws HlsException {
        if (httpLimits != null) return httpLimits;
        if (url == null) return HttpLimits.defaults();
        return HttpLimits.fromNative(HlsPublisher.nHttpLimits(url));
    }

    /**
     * Seed from an {@code hls://} / {@code hlss://} URL; a bad URL throws
     * {@code HlsException(URL)} from {@link #build()}. Replaces the HTTP limits set
     * before it with the URL's (its limit keys over the defaults).
     */
    public HlsPublisherBuilder fromUrl(String url) {
        this.url = Objects.requireNonNull(url, "url");
        this.httpLimits = null;
        return this;
    }

    /**
     * Build the publisher (binds the HTTP server immediately, unless
     * {@link #noServer()} was called).
     *
     * @throws HlsException {@code URL}, {@code BIND_FAILED}, {@code INVALID_CONFIG},
     *     {@code TLS}, {@code TLS_DISABLED} per the failure
     * @throws IllegalArgumentException on a malformed bind address
     */
    public HlsPublisher build() throws HlsException {
        long h = HlsPublisher.nBuild(url, bind, outputDir, segmentDurationMs, maxSegmentDurationMs,
            playlistWindow, mode == null ? -1 : mode.code(), authUser, authPass, corsOrigin, tlsCert, tlsKey,
            noServer,
            httpLimits != null,
            httpLimits == null ? -1 : httpLimits.maxConnections(),
            httpLimits == null ? -1 : httpLimits.requestTimeoutMs(),
            httpLimits == null ? -1 : httpLimits.writeTimeoutMs(),
            httpLimits == null ? -1 : httpLimits.minSendRate(),
            httpLimits == null ? -1 : httpLimits.sendBuffer(),
            httpLimits == null ? -1 : httpLimits.maxHeaderBytes(),
            httpLimits == null ? -1 : httpLimits.maxHeaders());
        if (h == 0) {
            throw new HlsException(HlsException.Kind.INTERNAL, "nBuild returned 0 without throwing");
        }
        return new HlsPublisher(h);
    }

    @Override public String toString() { return "HlsPublisherBuilder(...)"; }
}
