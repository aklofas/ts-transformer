package org.tstrans.hls;

import static org.junit.jupiter.api.Assertions.*;

import java.net.InetAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.function.BooleanSupplier;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.tstrans.HlsException;

/**
 * The HLS server's limits and statistics. A client that connects and sends nothing is
 * an idle connection: at the cap a newcomer takes its place, which the server counts.
 */
class HlsServerLimitsTest {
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
    void theLimitsSetterReplacesWhatTheUrlNamed(@TempDir Path dir) throws Exception {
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

    @Test
    void theHandleOfFinishServingReadsTheSameCounters(@TempDir Path dir) throws Exception {
        HlsPublisher pub = HlsServingTest.vod(dir);
        pub.pushTs(HlsServingTest.onePacket());
        pub.cutSegment();
        HlsServerHandle h = pub.finishServing();
        try {
            var c = java.net.http.HttpClient.newHttpClient();
            assertEquals(200,
                HlsServingTest.get(c, "http://127.0.0.1:" + h.localPort() + "/playlist.m3u8", null).statusCode());
            assertTrue(h.serverStats().connectionsAccepted() >= 1);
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
}
