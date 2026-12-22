package org.tstrans.hls;

import static org.junit.jupiter.api.Assertions.*;

import java.io.InputStream;
import java.net.InetAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Base64;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.function.BooleanSupplier;
import java.util.function.Supplier;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.condition.EnabledIfSystemProperty;
import org.junit.jupiter.api.io.TempDir;
import org.tstrans.HlsException;
import org.tstrans.NativeHandle;
import org.tstrans.TestSupport;
import org.tstrans.internal.HlsProbe;
import org.tstrans.internal.SlotProbe;
import org.tstrans.mpegts.MuxerConfig;
import org.tstrans.mpegts.VideoCodec;

/**
 * The HLS server's limits and statistics. A client that connects and sends nothing is
 * an idle connection: at the cap a newcomer takes its place, which the server counts.
 * The counters are the server's own, so a read never waits for a push: two tests hold
 * the publisher as a push does and read meanwhile.
 */
class HlsServerLimitsTest {
    /** How long a hold lasts, and the most a read beside it may take. */
    static final long HOLD_MS = 5_000;
    static final long READ_BOUND_MS = 2_000;
    static void waitUntil(String what, BooleanSupplier cond) throws InterruptedException {
        long deadline = System.nanoTime() + 10_000_000_000L;
        while (!cond.getAsBoolean()) {
            assertTrue(System.nanoTime() < deadline, "timed out waiting for " + what);
            Thread.sleep(10);
        }
    }

    static HlsPublisher serving(HlsPublisherBuilder b) throws HlsException {
        HlsPublisher pub = b.build();
        pub.pushTs(HlsServingTest.onePacket());
        pub.cutSegment();
        return pub;
    }

    /** Hold the one place of a one-connection server with a silent client, then fetch the playlist. */
    static void evictOneIdleClient(HlsPublisher pub) throws Exception {
        int port = pub.localPort().getAsInt();
        try (Socket idle = new Socket(InetAddress.getLoopbackAddress(), port)) {
            waitUntil("the first accept", () -> pub.serverStats().orElseThrow().connectionsAccepted() == 1);
            var c = java.net.http.HttpClient.newHttpClient();
            assertEquals(200, HlsServingTest.get(c, "http://127.0.0.1:" + port + "/playlist.m3u8", null).statusCode());
            waitUntil("the eviction", () -> pub.serverStats().orElseThrow().connectionsEvicted() == 1);
        }
    }

    @Test
    void serverStatsCountARequestAndAnEvictionWithTheCapFromAUrl(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder()
            .fromUrl("hls://127.0.0.1:0?max_connections=1&output_dir=" + dir));
        try {
            HlsServerStats idle = pub.serverStats().orElseThrow();
            assertEquals(0, idle.connectionsAccepted() + idle.connectionsRefusedCap() + idle.connectionsEvicted()
                + idle.requestTimeouts() + idle.headsTooLarge() + idle.writeTimeouts() + idle.acceptErrors()
                + idle.tlsHandshakeFailures() + idle.authRejected());
            evictOneIdleClient(pub);
            HlsServerStats s = pub.serverStats().orElseThrow();
            assertEquals(2, s.connectionsAccepted());
            assertEquals(1, s.connectionsEvicted());
            assertEquals(0, s.connectionsRefusedCap());
        } finally {
            pub.close();
        }
    }

    @Test
    void theLimitsSetterSetsTheSameCapAsTheUrlKey(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .httpLimits(HttpLimits.defaults().withMaxConnections(1)));
        try {
            evictOneIdleClient(pub);
            HlsServerStats s = pub.serverStats().orElseThrow();
            assertEquals(2, s.connectionsAccepted());
            assertEquals(1, s.connectionsEvicted());
        } finally {
            pub.close();
        }
    }

    @Test
    void aLimitsValueFromTheDefaultsReplacesWhatTheUrlNamed(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder()
            .fromUrl("hls://127.0.0.1:0?max_connections=1&output_dir=" + dir)
            .httpLimits(HttpLimits.defaults().withMaxConnections(8)));
        try {
            int port = pub.localPort().getAsInt();
            try (Socket a = new Socket(InetAddress.getLoopbackAddress(), port);
                 Socket b = new Socket(InetAddress.getLoopbackAddress(), port)) {
                waitUntil("two accepts", () -> pub.serverStats().orElseThrow().connectionsAccepted() == 2);
                assertEquals(0, pub.serverStats().orElseThrow().connectionsEvicted());
            }
        } finally {
            pub.close();
        }
    }

    @Test
    void aHeadOverTheLimitIsCounted(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .httpLimits(HttpLimits.defaults().withMaxHeaderBytes(256)));
        try {
            int port = pub.localPort().getAsInt();
            try (Socket c = new Socket(InetAddress.getLoopbackAddress(), port)) {
                c.setSoTimeout(10_000);
                String head = "GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\nX-Pad: " + "a".repeat(1024) + "\r\n\r\n";
                c.getOutputStream().write(head.getBytes(StandardCharsets.US_ASCII));
                byte[] buf = new byte[64];
                int n = c.getInputStream().read(buf);
                assertTrue(new String(buf, 0, n, StandardCharsets.US_ASCII).startsWith("HTTP/1.1 431"));
            }
            waitUntil("the 431 to count", () -> pub.serverStats().orElseThrow().headsTooLarge() == 1);
        } finally {
            pub.close();
        }
    }

    static int getPlaylist(int port, String authHeader) throws Exception {
        var c = java.net.http.HttpClient.newHttpClient();
        return HlsServingTest.get(c, "http://127.0.0.1:" + port + "/playlist.m3u8", authHeader).statusCode();
    }

    @Test
    void theHandleOfFinishServingReadsTheSameCounters(@TempDir Path dir) throws Exception {
        HlsPublisher pub = HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .mode(HlsMode.EVENT).build();
        pub.pushTs(HlsServingTest.onePacket());
        pub.cutSegment();
        int port = pub.localPort().getAsInt();
        assertEquals(200, getPlaylist(port, null));
        assertEquals(1, pub.serverStats().orElseThrow().connectionsAccepted());
        HlsServerHandle h = pub.finishServing();
        try {
            assertEquals(1, h.serverStats().connectionsAccepted());
            assertEquals(200, getPlaylist(port, null));
            assertEquals(2, h.serverStats().connectionsAccepted());
        } finally {
            h.close();
        }
        assertThrows(IllegalStateException.class, h::serverStats);
    }

    @Test
    void serverStatsIsEmptyWithoutAServerAndThrowsAfterFinish(@TempDir Path dir) throws Exception {
        HlsPublisher filesOnly = HlsPublisher.builder().noServer().outputDir(dir.toString()).build();
        try {
            assertTrue(filesOnly.serverStats().isEmpty());
        } finally {
            filesOnly.close();
        }
        HlsPublisher pub = HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString()).build();
        pub.finish();
        assertThrows(IllegalStateException.class, pub::serverStats);
    }

    @Test
    void aLimitTheServerCannotRunWithIsRefusedAtBuild(@TempDir Path dir) {
        HttpLimits[] bad = {
            HttpLimits.defaults().withMaxConnections(0),
            HttpLimits.defaults().withRequestTimeoutMs(0),
            HttpLimits.defaults().withWriteTimeoutMs(0),
            HttpLimits.defaults().withMaxHeaderBytes(0),
            HttpLimits.defaults().withMaxHeaders(0),
            HttpLimits.defaults().withMaxHeaderBytes(64 * 1024 + 1),
            HttpLimits.defaults().withMaxHeaders(1025),
        };
        for (HttpLimits limits : bad) {
            HlsException e = assertThrows(HlsException.class, () -> HlsPublisher.builder()
                .bind("127.0.0.1:0").outputDir(dir.toString()).httpLimits(limits).build());
            assertEquals(HlsException.Kind.INVALID_CONFIG, e.kind());
        }
    }

    @Test
    void aNegativeLimitIsRefusedBeforeTheNativeIsCalled() {
        assertThrows(IllegalArgumentException.class, () -> HttpLimits.defaults().withMaxConnections(-1));
        assertThrows(IllegalArgumentException.class, () -> HttpLimits.defaults().withSendBuffer(-5));
    }

    /** A mux publisher over a serving publisher, and the server's port (read before the shell takes it). */
    record Mux(MuxPublisher mp, int port) {}

    static MuxerConfig video() {
        return MuxerConfig.builder().programNumber(1).pmtPid(0x100).addVideo(0x101, VideoCodec.H264).build();
    }

    static Mux mux(HlsPublisherBuilder b) throws Exception {
        HlsPublisher pub = b.mode(HlsMode.EVENT).build();
        int port = pub.localPort().getAsInt();
        return new Mux(MuxPublisher.withConfigHls(pub, video()), port);
    }

    /**
     * Hold {@code holder}'s slot on another thread as a push holds it, read meanwhile, and
     * return what the read gave. Fails if the read waited for the hold, or the hold had ended
     * before the read answered.
     */
    static <T> T holdAndRead(NativeHandle holder, Supplier<T> read) throws Exception {
        CompletableFuture<Boolean> hold = CompletableFuture.supplyAsync(() -> HlsProbe.holdSlot(holder, HOLD_MS));
        waitUntil("the hold", () -> SlotProbe.held(holder));
        CompletableFuture<T> got = CompletableFuture.supplyAsync(read);
        T value;
        try {
            value = got.get(READ_BOUND_MS, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            throw new AssertionError("the read waited behind the held push", e);
        }
        assertTrue(SlotProbe.held(holder), "the hold had ended when the read answered");
        assertTrue(hold.get(HOLD_MS + 10_000, TimeUnit.MILLISECONDS), "the hold found the handle closed");
        return value;
    }

    @Test
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void serverStatsAnswersWhileAPushHoldsThePublisher(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString()));
        try {
            assertEquals(200, getPlaylist(pub.localPort().getAsInt(), null));
            Optional<HlsServerStats> s = holdAndRead(pub, pub::serverStats);
            assertEquals(1, s.orElseThrow().connectionsAccepted());
        } finally {
            pub.close();
        }
    }

    @Test
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aMuxPublisherReadsTheServerStatsWhileAPushHoldsIt(@TempDir Path dir) throws Exception {
        Mux m = mux(HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString()));
        try {
            m.mp().pushVideo(TestSupport.syntheticH264Idr(), 0, true);
            m.mp().cutSegment();
            assertEquals(200, getPlaylist(m.port(), null));
            Optional<HlsServerStats> s = holdAndRead(m.mp(), m.mp()::serverStats);
            assertEquals(1, s.orElseThrow().connectionsAccepted());
        } finally {
            m.mp().close();
        }
    }

    @Test
    void aMuxPublisherCountsRequestsWhileTheStreamIsLive(@TempDir Path dir) throws Exception {
        Mux m = mux(HlsPublisher.builder().fromUrl("hls://127.0.0.1:0?max_connections=1&output_dir=" + dir));
        MuxPublisher mp = m.mp();
        for (int i = 0; i < 3; i++) mp.pushVideo(TestSupport.syntheticH264Idr(), i * 3000L, i == 0);
        mp.cutSegment();
        assertEquals(0, mp.serverStats().orElseThrow().connectionsAccepted());
        try (Socket idle = new Socket(InetAddress.getLoopbackAddress(), m.port())) {
            waitUntil("the first accept", () -> mp.serverStats().orElseThrow().connectionsAccepted() == 1);
            assertEquals(200, getPlaylist(m.port(), null));
            waitUntil("the eviction", () -> mp.serverStats().orElseThrow().connectionsEvicted() == 1);
        }
        HlsPublisher pub = mp.finishIntoPublisher();
        try {
            assertThrows(IllegalStateException.class, mp::serverStats);
            HlsServerStats after = pub.serverStats().orElseThrow();
            assertEquals(2, after.connectionsAccepted());
            assertEquals(1, after.connectionsEvicted());
        } finally {
            pub.close();
        }
    }

    @Test
    void aMuxPublisherWithoutAServerReadsEmpty(@TempDir Path dir) throws Exception {
        HlsPublisher pub = HlsPublisher.builder().noServer().outputDir(dir.toString()).build();
        MuxPublisher mp = MuxPublisher.withConfigHls(pub, video());
        try {
            assertTrue(mp.serverStats().isEmpty());
        } finally {
            mp.close();
        }
    }

    /** Connect, send nothing, and time how long the server takes to close, in ms. */
    static long msUntilClosed(int port) throws Exception {
        long start = System.nanoTime();
        try (Socket c = new Socket(InetAddress.getLoopbackAddress(), port)) {
            c.setSoTimeout(30_000);
            InputStream in = c.getInputStream();
            try {
                while (in.read() >= 0) { /* nothing is sent; read to the close */ }
            } catch (java.net.SocketException | SocketTimeoutException e) {
                // a reset or the timeout: the elapsed time says which
            }
        }
        return (System.nanoTime() - start) / 1_000_000;
    }

    @Test
    void oneLimitChangedKeepsTheOthersTheUrlNamed(@TempDir Path dir) throws Exception {
        HlsPublisherBuilder b = HlsPublisher.builder()
            .fromUrl("hls://127.0.0.1:0?request_timeout=1500&max_connections=4&output_dir=" + dir);
        b.httpLimits(b.httpLimits().withMaxConnections(8));
        assertEquals(8, b.httpLimits().maxConnections());
        assertEquals(1500, b.httpLimits().requestTimeoutMs());
        HlsPublisher pub = serving(b);
        try {
            long took = msUntilClosed(pub.localPort().getAsInt());
            assertTrue(took >= 1400 && took < 6000, "the idle connection was closed after " + took + " ms");
        } finally {
            pub.close();
        }
    }

    @Test
    void aLaterUrlReplacesTheLimitsSetBeforeIt(@TempDir Path dir) throws Exception {
        HlsPublisherBuilder b = HlsPublisher.builder()
            .httpLimits(HttpLimits.defaults().withRequestTimeoutMs(8_000).withMaxConnections(9))
            .fromUrl("hls://127.0.0.1:0?request_timeout=1500&output_dir=" + dir);
        assertEquals(HttpLimits.defaults().withRequestTimeoutMs(1500), b.httpLimits());
        HlsPublisher pub = serving(b);
        try {
            long took = msUntilClosed(pub.localPort().getAsInt());
            assertTrue(took >= 1400 && took < 6000, "the idle connection was closed after " + took + " ms");
        } finally {
            pub.close();
        }
    }

    @Test
    void aLimitsCallAfterTheUrlChangesWhatTheUrlSet() throws Exception {
        HlsPublisherBuilder b = HlsPublisher.builder().fromUrl("hls://127.0.0.1:0?request_timeout=1500");
        b.httpLimits(b.httpLimits().withMaxConnections(9));
        assertEquals(HttpLimits.defaults().withRequestTimeoutMs(1500).withMaxConnections(9), b.httpLimits());
    }

    @Test
    void theLimitsInEffectReadTheDefaultsAndWhatWasSet() throws Exception {
        HttpLimits d = HlsPublisher.builder().httpLimits();
        assertEquals(HttpLimits.defaults(), d);
        assertEquals(256, d.maxConnections());
        assertEquals(10_000, d.requestTimeoutMs());
        assertEquals(30_000, d.writeTimeoutMs());
        assertEquals(32 * 1024, d.minSendRate());
        assertEquals(256 * 1024, d.sendBuffer());
        assertEquals(16 * 1024, d.maxHeaderBytes());
        assertEquals(64, d.maxHeaders());
        assertEquals("HttpLimits(maxConnections=256, requestTimeoutMs=10000, writeTimeoutMs=30000, "
            + "minSendRate=32768, sendBuffer=262144, maxHeaderBytes=16384, maxHeaders=64)", d.toString());

        HlsPublisherBuilder b = HlsPublisher.builder().fromUrl("hls://127.0.0.1:0?write_timeout=700&max_headers=9");
        HttpLimits fromUrl = b.httpLimits();
        assertEquals(d.withWriteTimeoutMs(700).withMaxHeaders(9), fromUrl);
        assertEquals(fromUrl.hashCode(), d.withWriteTimeoutMs(700).withMaxHeaders(9).hashCode());
        b.httpLimits(fromUrl.withSendBuffer(0));
        assertEquals(d.withWriteTimeoutMs(700).withMaxHeaders(9).withSendBuffer(0), b.httpLimits());
        assertNotEquals(d, b.httpLimits());

        HlsException e = assertThrows(HlsException.class,
            () -> HlsPublisher.builder().fromUrl("hls://127.0.0.1:0?max_connections=lots").httpLimits());
        assertEquals(HlsException.Kind.URL, e.kind());
    }

    @Test
    void basicAuthRefusesAnEmptyOrColonCredentialAtBuild(@TempDir Path dir) {
        String[][] refused = {{"", "hunter2"}, {"viewer", ""}, {"vie:wer", "hunter2"}};
        for (String[] pair : refused) {
            HlsException e = assertThrows(HlsException.class, () -> HlsPublisher.builder()
                .bind("127.0.0.1:0").outputDir(dir.toString()).basicAuth(pair[0], pair[1]).build());
            assertEquals(HlsException.Kind.INVALID_CONFIG, e.kind(), String.join(" / ", pair));
            assertFalse(e.getMessage().contains("hunter2"), e.getMessage());
            assertFalse(e.getMessage().contains("vie:wer"), e.getMessage());
        }
    }

    static String basic(String userPass) {
        return "Basic " + Base64.getEncoder().encodeToString(userPass.getBytes(StandardCharsets.UTF_8));
    }

    @Test
    void basicAuthTakesAColonInThePassword(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .basicAuth("viewer", "a:b"));
        try {
            int port = pub.localPort().getAsInt();
            assertEquals(401, getPlaylist(port, null));
            assertEquals(200, getPlaylist(port, basic("viewer:a:b")));
            assertEquals(401, getPlaylist(port, basic("viewer:a")));
        } finally {
            pub.close();
        }
    }

    @Test
    void corsOriginAnswersAPreflightBeforeAuthAndMarksEveryResponse(@TempDir Path dir) throws Exception {
        HlsPublisher pub = serving(HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .basicAuth("viewer", "hunter2").corsOrigin("https://ui.example"));
        try (Socket s = new Socket(InetAddress.getLoopbackAddress(), pub.localPort().getAsInt())) {
            // java.net.http refuses to set the two headers a browser's preflight has.
            s.setSoTimeout(10_000);
            s.getOutputStream().write(("OPTIONS /playlist.m3u8 HTTP/1.1\r\nHost: t\r\n"
                + "Origin: https://ui.example\r\nAccess-Control-Request-Method: GET\r\n\r\n"
                + "GET /playlist.m3u8 HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
                .getBytes(StandardCharsets.US_ASCII));
            String both = new String(s.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
            assertTrue(both.startsWith("HTTP/1.1 204 "), both);
            int second = both.indexOf("HTTP/1.1 401 ");
            assertTrue(second > 0, both);
            String allowed = "access-control-allow-origin: https://ui.example\r\n";
            assertTrue(both.substring(0, second).contains(allowed), both);
            assertTrue(both.substring(second).contains(allowed), both);
        } finally {
            pub.close();
        }
    }

    @Test
    void corsOriginRefusesTextThatIsNoOriginAtBuild(@TempDir Path dir) throws Exception {
        for (String origin : new String[] {
                "", "ui.example", "https://ui.example/", "https://UI.example", "https://ui.example:443",
                "http://ui.example:80", "https://ui.example\r\nX-Injected: 1"}) {
            Supplier<HlsPublisherBuilder> b = () -> HlsPublisher.builder()
                .bind("127.0.0.1:0").outputDir(dir.toString()).corsOrigin(origin);
            HlsException e = assertThrows(HlsException.class, () -> b.get().build(), origin);
            assertEquals(HlsException.Kind.INVALID_CONFIG, e.kind(), origin);
            b.get().noServer().build().close();
        }
    }
}
