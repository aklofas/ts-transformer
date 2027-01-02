package org.tstrans.hls;

import static org.junit.jupiter.api.Assertions.*;

import java.io.IOException;
import java.net.ServerSocket;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.stream.Stream;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.tstrans.HlsException;

class HlsPublisherTest {
    /** 376 bytes = 2 × 188-byte TS packets (aligned). */
    static byte[] twoPackets() {
        byte[] b = new byte[376];
        b[0] = 0x47;
        b[188] = 0x47;
        return b;
    }

    static HlsPublisher open(Path dir) throws HlsException {
        return HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .segmentDurationMs(1000).playlistWindow(3).mode(HlsMode.LIVE).build();
    }

    static long countTs(Path dir) throws IOException {
        try (Stream<Path> s = Files.list(dir)) {
            return s.filter(p -> p.toString().endsWith(".ts")).count();
        }
    }

    @Test
    void localAddrIsAnInetSocketAddress(@TempDir Path dir) throws Exception {
        HlsPublisher pub = open(dir);
        java.net.InetSocketAddress a = pub.localAddr().orElseThrow();
        assertInstanceOf(java.net.Inet4Address.class, a.getAddress());
        assertEquals("127.0.0.1", a.getAddress().getHostAddress());
        assertEquals(java.util.OptionalInt.of(a.getPort()), pub.localPort());
        assertTrue(a.getPort() > 0, "the kernel's port for :0");
        pub.finish();
        assertThrows(IllegalStateException.class, pub::localAddr);
        assertThrows(IllegalStateException.class, pub::localPort);
    }

    @Test
    void localPortIsEmptyWithoutAServer(@TempDir Path dir) throws Exception {
        HlsPublisher pub = HlsPublisher.builder().noServer().outputDir(dir.toString()).build();
        try {
            assertEquals(java.util.Optional.empty(), pub.localAddr());
            assertEquals(java.util.OptionalInt.empty(), pub.localPort());
        } finally {
            pub.finish();
        }
    }

    @Test
    void pushCutFinishWritesFiles(@TempDir Path dir) throws Exception {
        HlsPublisher pub = open(dir);
        assertTrue(pub.localAddr().isPresent());
        assertTrue(pub.localPort().orElseThrow() > 0);
        assertEquals("HlsPublisher(open)", pub.toString());

        pub.pushTs(twoPackets());
        pub.cutSegment();
        pub.pushTs(twoPackets());
        pub.cutSegment();

        PublisherStats s = pub.stats();
        assertEquals(2, s.segmentsWritten());
        assertEquals(752, s.bytesWritten());
        HlsStats h = pub.hlsStats();
        assertEquals(2, h.segmentsWritten());
        assertEquals(0, h.forcedCuts());
        assertTrue(pub.renderPlaylist(false).contains("#EXTM3U"));

        pub.finish();
        assertEquals("HlsPublisher(finished)", pub.toString());
        assertTrue(Files.exists(dir.resolve("playlist.m3u8")));
        assertTrue(countTs(dir) > 0, "no .ts segments written");
    }

    @Test
    void opsAfterFinishThrowIllegalState(@TempDir Path dir) throws Exception {
        HlsPublisher pub = open(dir);
        pub.finish();
        assertThrows(IllegalStateException.class, () -> pub.pushTs(twoPackets()));
        assertThrows(IllegalStateException.class, pub::localPort);
        assertThrows(IllegalStateException.class, pub::finish);
        pub.close(); // quiet, idempotent
        pub.close();
    }

    @Test
    void closeIsQuietAndIdempotent(@TempDir Path dir) throws Exception {
        HlsPublisher pub = open(dir);
        pub.pushTs(twoPackets());
        pub.close();
        pub.close();
        assertTrue(Files.exists(dir.resolve("playlist.m3u8")), "close() finishes the publisher");
        assertThrows(IllegalStateException.class, pub::stats);
    }

    @Test
    void unalignedPushRejected(@TempDir Path dir) throws Exception {
        try (HlsPublisher pub = open(dir)) {
            HlsException e = assertThrows(HlsException.class, () -> pub.pushTs(new byte[187]));
            assertEquals(HlsException.Kind.UNALIGNED_PUSH_TS, e.kind());
        }
    }

    @Test
    void badBindThrowsIllegalArgument() {
        assertThrows(IllegalArgumentException.class,
            () -> HlsPublisher.builder().bind("not-an-addr").build());
    }

    @Test
    void fromUrlBadSchemeThrowsUrlKind() {
        HlsException e = assertThrows(HlsException.class,
            () -> HlsPublisher.builder().fromUrl("rtsp://example.com:8000").build());
        assertEquals(HlsException.Kind.URL, e.kind());
    }

    @Test
    void fromUrlThenBindOverridesPort(@TempDir Path dir) throws Exception {
        // URL names port 1 (unbindable without privileges); the later bind() must win.
        try (HlsPublisher pub = HlsPublisher.builder()
                .fromUrl("hls://127.0.0.1:1")
                .outputDir(dir.toString())
                .bind("127.0.0.1:0")
                .build()) {
            assertTrue(pub.localPort().orElseThrow() > 1);
        }
    }

    /**
     * Build with {@code b}, expecting it to fail with an {@link HlsException}. If it
     * unexpectedly succeeds, closes the publisher (avoiding a leaked bound port +
     * runtime threads) and fails the test.
     */
    static HlsException expectBuildFailure(HlsPublisherBuilder b) {
        HlsPublisher p;
        try {
            p = b.build();
        } catch (HlsException e) {
            return e;
        }
        p.close();
        fail("build unexpectedly succeeded");
        return null; // unreachable
    }

    @Test
    void bindFailedOnOccupiedPort(@TempDir Path dir) throws Exception {
        Path segment = Files.writeString(dir.resolve("segment_00000.ts"), "a segment");
        Path playlist = Files.writeString(dir.resolve("playlist.m3u8"), "a playlist");
        try (ServerSocket occupied = new ServerSocket(0, 1, java.net.InetAddress.getLoopbackAddress())) {
            int port = occupied.getLocalPort();
            HlsException e = expectBuildFailure(HlsPublisher.builder()
                .bind("127.0.0.1:" + port).outputDir(dir.toString()));
            assertEquals(HlsException.Kind.BIND_FAILED, e.kind());
        }
        assertEquals("a segment", Files.readString(segment));
        assertEquals("a playlist", Files.readString(playlist));
    }

    @Test
    void noServerBuildsTwiceOnTheSameBindAndFinishesToFiles(@TempDir Path dir) throws Exception {
        Path dirA = Files.createDirectory(dir.resolve("a"));
        Path dirB = Files.createDirectory(dir.resolve("b"));
        HlsPublisher a = HlsPublisher.builder().bind("127.0.0.1:8080").noServer()
            .outputDir(dirA.toString()).mode(HlsMode.EVENT).build();
        HlsPublisher b = HlsPublisher.builder().bind("127.0.0.1:8080").noServer()
            .outputDir(dirB.toString()).mode(HlsMode.EVENT).build();
        try {
            assertTrue(a.localAddr().isEmpty());
            assertTrue(b.localAddr().isEmpty());
            assertEquals(java.util.OptionalInt.empty(), a.localPort());
            byte[] ts = new byte[376];
            for (int i = 0; i < ts.length; i += 188) ts[i] = 0x47;
            a.pushTs(ts);
            a.cutSegment();
            a.finish();
        } finally {
            b.close();
        }
        assertTrue(Files.readString(dirA.resolve("playlist.m3u8")).contains("#EXT-X-ENDLIST"));
    }

    @Test
    void finishServingIsRefusedWithoutAServer(@TempDir Path dir) throws Exception {
        HlsPublisher p = HlsPublisher.builder().noServer().outputDir(dir.toString())
            .mode(HlsMode.EVENT).build();
        byte[] ts = new byte[376];
        for (int i = 0; i < ts.length; i += 188) ts[i] = 0x47;
        p.pushTs(ts);
        p.cutSegment();
        HlsException e = assertThrows(HlsException.class, p::finishServing);
        assertEquals(HlsException.Kind.INVALID_CONFIG, e.kind());
        assertTrue(Files.readString(dir.resolve("playlist.m3u8")).contains("#EXT-X-ENDLIST"));
    }

    /**
     * 500 ms is the shortest segment duration; below it the build is refused.
     * EVENT mode: a LIVE window refuses 499 ms too.
     */
    @Test
    void segmentDurationFloor(@TempDir Path dir) throws Exception {
        HlsException e = expectBuildFailure(HlsPublisher.builder().noServer()
            .outputDir(dir.toString()).segmentDurationMs(499).mode(HlsMode.EVENT));
        assertEquals(HlsException.Kind.INVALID_CONFIG, e.kind());
        HlsPublisher.builder().noServer().outputDir(dir.toString()).segmentDurationMs(500)
            .mode(HlsMode.EVENT).build().finish();
    }

    @Test
    void invalidConfigRejectedAtBuild(@TempDir Path dir) {
        // LIVE needs playlist_window × segment_duration ≥ 3 × ceil(segment_duration).
        HlsException e = expectBuildFailure(HlsPublisher.builder()
            .bind("127.0.0.1:0").outputDir(dir.toString())
            .segmentDurationMs(1000).playlistWindow(1).mode(HlsMode.LIVE));
        assertEquals(HlsException.Kind.INVALID_CONFIG, e.kind());
    }

    @Test
    void missingCertFileIsIoKind(@TempDir Path dir) {
        // tst-hls reads the PEM with map_err(HlsError::Io) before any TLS parsing,
        // so a missing file is IO (TLS covers parse failures).
        HlsException e = expectBuildFailure(HlsPublisher.builder()
            .bind("127.0.0.1:0").outputDir(dir.toString())
            .enableTls(dir.resolve("missing.pem").toString(), dir.resolve("missing.key").toString()));
        assertEquals(HlsException.Kind.IO, e.kind());
    }

    @Test
    void cutSegmentWithDurationRejectsNegative(@TempDir Path dir) throws Exception {
        try (HlsPublisher pub = open(dir)) {
            assertThrows(IllegalArgumentException.class, () -> pub.cutSegmentWithDuration(-1));
        }
    }

    @Test
    void cutWithDurationRecordsExtinf(@TempDir Path dir) throws Exception {
        HlsPublisher pub = HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.toString())
            .segmentDurationMs(1000).playlistWindow(3).mode(HlsMode.EVENT).build();
        pub.pushTs(twoPackets());
        pub.cutSegmentWithDuration(1_200_000L);  // rounds to the 1 s target
        pub.pushTs(twoPackets());
        pub.cutSegmentWithDuration(3_200_000L);  // does not: the target is listed
        String pl = pub.renderPlaylist(false);
        long held = pub.hlsStats().heldDurations();
        pub.finish();
        assertTrue(pl.contains("#EXTINF:1.200,\nsegment_00000.ts\n#EXTINF:1.000,"), pl);
        assertEquals(1, held);
    }

    @Test
    void maxSegmentDurationSetAndZero(@TempDir Path dir) throws Exception {
        try (HlsPublisher a = HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.resolve("a").toString())
                .segmentDurationMs(4000).maxSegmentDurationMs(8000).build()) {
            assertNotNull(a);
        }
        try (HlsPublisher b = HlsPublisher.builder().bind("127.0.0.1:0").outputDir(dir.resolve("b").toString())
                .maxSegmentDurationMs(0).build()) {
            assertNotNull(b);
        }
    }

    @Test
    void builderRejectsNegativeAndZeroInputs() {
        assertThrows(IllegalArgumentException.class, () -> HlsPublisher.builder().segmentDurationMs(0));
        assertThrows(IllegalArgumentException.class, () -> HlsPublisher.builder().maxSegmentDurationMs(-1));
        assertThrows(IllegalArgumentException.class, () -> HlsPublisher.builder().playlistWindow(-1));
    }

    @Test
    void implementsPublisher(@TempDir Path dir) throws Exception {
        try (HlsPublisher pub = open(dir)) {
            assertTrue(pub instanceof Publisher);
        }
    }
}
