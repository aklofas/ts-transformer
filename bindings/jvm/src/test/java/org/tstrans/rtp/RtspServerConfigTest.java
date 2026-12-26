package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.*;
import static org.tstrans.TestSupport.isLinux;
import static org.tstrans.TestSupport.roundtripConfig;

import org.junit.jupiter.api.Test;

class RtspServerConfigTest {

    @Test
    void defaultsMatchTstPy() {
        RtspServerConfig c = RtspServerConfig.of("0.0.0.0:8554");
        assertEquals("0.0.0.0:8554", c.bindAddr());
        assertTrue(c.auth().isEmpty());
        assertEquals(100, c.maxSessions());
        assertEquals(60, c.sessionTimeoutSecs());
        assertEquals(256, c.fanoutCapacity());
        assertEquals(2000, c.gracefulShutdownDrainMs());
        assertTrue(c.tlsCert().isEmpty());
        assertTrue(c.tlsKey().isEmpty());
        assertFalse(c.acceptUnregisteredPublishers());
        assertFalse(c.endPublishMountOnPublisherExit());
        assertEquals(0L, c.publishIdleTimeoutMs());
        assertTrue(c.allowUdpMedia().isEmpty());
        assertTrue(c.maxReaders().isEmpty());
        assertFalse(c.acceptDigestWithoutQop());
    }

    @Test
    void allowUdpMediaRoundTrips() {
        RtspServerConfig off = RtspServerConfig.builder().allowUdpMedia(false).build();
        assertEquals(java.util.Optional.of(false), off.allowUdpMedia());
        assertTrue(off.toString().contains("allowUdpMedia=false"));
        RtspServerConfig on = RtspServerConfig.builder().allowUdpMedia(true).build();
        assertEquals(java.util.Optional.of(true), on.allowUdpMedia());
        assertTrue(RtspServerConfig.builder().build().toString().contains("allowUdpMedia=None"));
    }

    @Test
    void maxReadersRoundTripsAndRefusesANegativeCap() {
        RtspServerConfig two = RtspServerConfig.builder().maxReaders(2).build();
        assertEquals(java.util.OptionalInt.of(2), two.maxReaders());
        assertTrue(two.toString().contains("maxReaders=2"));
        assertEquals(java.util.OptionalInt.of(0),
            RtspServerConfig.builder().maxReaders(0).build().maxReaders());
        assertTrue(RtspServerConfig.builder().build().toString().contains("maxReaders=None"));
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().maxReaders(-1).build());
    }

    @Test
    void acceptDigestWithoutQopRoundTrips() {
        RtspServerConfig on = RtspServerConfig.builder().acceptDigestWithoutQop(true).build();
        assertTrue(on.acceptDigestWithoutQop());
        assertTrue(on.toString().contains("acceptDigestWithoutQop=true"));
    }

    @Test
    void publishIdleTimeoutMsRoundTrips() {
        RtspServerConfig c = RtspServerConfig.builder().publishIdleTimeoutMs(1500).build();
        assertEquals(1500L, c.publishIdleTimeoutMs());
        assertTrue(c.toString().contains("publishIdleTimeoutMs=1500"));
    }

    @Test
    void negativePublishIdleTimeoutMsIsRefused() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().publishIdleTimeoutMs(-1).build());
    }

    @Test
    void endPublishMountOnPublisherExitRoundTrips() {
        RtspServerConfig on = RtspServerConfig.builder().endPublishMountOnPublisherExit(true).build();
        assertTrue(on.endPublishMountOnPublisherExit());
        assertTrue(on.toString().contains("endPublishMountOnPublisherExit=true"));
    }

    @Test
    void publishMountConfigInheritsByDefault() {
        assertTrue(PublishMountConfig.defaults().endOnPublisherExit().isEmpty());
        assertEquals(java.util.Optional.of(true),
            PublishMountConfig.builder().endOnPublisherExit(true).build().endOnPublisherExit());
        assertEquals(java.util.Optional.of(false),
            PublishMountConfig.builder().endOnPublisherExit(false).build().endOnPublisherExit());
        assertEquals("PublishMountConfig(endOnPublisherExit=inherit)",
            PublishMountConfig.defaults().toString());
    }

    @Test
    void acceptUnregisteredPublishersRoundTrips() {
        RtspServerConfig on = RtspServerConfig.builder().acceptUnregisteredPublishers(true).build();
        assertTrue(on.acceptUnregisteredPublishers());
        assertTrue(on.toString().contains("acceptUnregisteredPublishers=true"));
        RtspServerConfig off = RtspServerConfig.builder().acceptUnregisteredPublishers(false).build();
        assertFalse(off.acceptUnregisteredPublishers());
    }

    @Test
    void builderUsesDefaultBindAddr() {
        RtspServerConfig c = RtspServerConfig.builder().build();
        assertEquals("0.0.0.0:8554", c.bindAddr());
    }

    @Test
    void rejectsNonPositiveMaxSessions() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().maxSessions(0).build());
    }

    @Test
    void rejectsNonPositiveSessionTimeout() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().sessionTimeoutSecs(0).build());
    }

    @Test
    void rejectsNonPositiveFanoutCapacity() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().fanoutCapacity(0).build());
    }

    @Test
    void fanoutCapacityIsBounded() throws Exception {
        for (int frames : new int[] {8_193, Integer.MAX_VALUE}) {
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> RtspServerConfig.builder().fanoutCapacity(frames).build());
            assertEquals("fanoutCapacity must be between 1 and 8192; got " + frames, e.getMessage());
        }
        RtspServerConfig bound = RtspServerConfig.builder()
            .bindAddr("127.0.0.1:0").fanoutCapacity(8_192).build();
        assertEquals(8_192, bound.fanoutCapacity());
        // The server takes the bound too, and makes a mount's queue of it.
        if (isLinux()) {
            try (RtspServer server = RtspServer.start(bound);
                 MountHandle mount = server.addUnicastMount("/live", roundtripConfig())) {
                assertNotNull(mount);
            }
        }
    }

    @Test
    void rejectsNegativeDrain() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().gracefulShutdownDrainMs(-1).build());
    }

    @Test
    void rejectsTlsCertWithoutKey() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().tlsCert("cert.pem").build());
    }

    @Test
    void rejectsTlsKeyWithoutCert() {
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().tlsKey("key.pem").build());
    }

    @Test
    void acceptsBothTlsPaths() {
        RtspServerConfig c = RtspServerConfig.builder()
            .bindAddr("rtsps://127.0.0.1:0")
            .tlsCert("cert.pem").tlsKey("key.pem").build();
        assertTrue(c.tlsCert().isPresent());
        assertTrue(c.tlsKey().isPresent());
    }

    @Test
    void rejectsTlsPathsOnPlaintextBind() {
        IllegalArgumentException ex = assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder()
                .bindAddr("127.0.0.1:0")
                .tlsCert("/tmp/cert.pem").tlsKey("/tmp/key.pem")
                .build());
        assertTrue(ex.getMessage().contains("rtsps://"));
    }

    @Test
    void tlsCertWithoutKeyIsRejected() {
        IllegalArgumentException ex = assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder()
                .bindAddr("rtsps://127.0.0.1:0")
                .tlsCert("/tmp/cert.pem")
                .build());
        assertTrue(ex.getMessage().contains("both or neither"));
    }

    @Test
    void tlsPathsRoundTripThroughAccessors() {
        var cfg = RtspServerConfig.builder()
            .bindAddr("rtsps://127.0.0.1:0")
            .tlsCert("/tmp/cert.pem").tlsKey("/tmp/key.pem")
            .build();
        assertEquals("/tmp/cert.pem", cfg.tlsCert().orElseThrow());
        assertEquals("/tmp/key.pem", cfg.tlsKey().orElseThrow());
    }

    @Test
    void authAcceptsBasicAndDigestAndRejectsOther() {
        RtspServerConfig b = RtspServerConfig.builder()
            .auth(new BasicAuth("u", "p", "realm")).build();
        assertTrue(b.auth().get() instanceof BasicAuth);
        RtspServerConfig d = RtspServerConfig.builder()
            .auth(new DigestAuth("u", "p", DigestAlgorithm.MD5, "realm")).build();
        assertTrue(d.auth().get() instanceof DigestAuth);
        assertThrows(IllegalArgumentException.class,
            () -> RtspServerConfig.builder().auth("not-an-auth").build());
    }

    @Test
    void undeliveredTimeoutMsRoundTrips() {
        assertTrue(RtspServerConfig.builder().build().undeliveredTimeoutMs().isEmpty());
        for (long ms : new long[] {1_000, 60_000}) {
            RtspServerConfig c = RtspServerConfig.builder().undeliveredTimeoutMs(ms).build();
            assertEquals(ms, c.undeliveredTimeoutMs().orElseThrow());
            assertTrue(c.toString().contains("undeliveredTimeoutMs=" + ms));
        }
        for (long ms : new long[] {-1, 0, 999, 60_001}) {
            assertThrows(IllegalArgumentException.class,
                () -> RtspServerConfig.builder().undeliveredTimeoutMs(ms).build());
        }
    }

    @Test
    void writeTimeoutMsRoundTrips() {
        assertTrue(RtspServerConfig.builder().build().writeTimeoutMs().isEmpty());
        for (long ms : new long[] {1_000, 300_000}) {
            RtspServerConfig c = RtspServerConfig.builder().writeTimeoutMs(ms).build();
            assertEquals(ms, c.writeTimeoutMs().orElseThrow());
            assertTrue(c.toString().contains("writeTimeoutMs=" + ms));
        }
        for (long ms : new long[] {-1, 0, 999, 300_001}) {
            assertThrows(IllegalArgumentException.class,
                () -> RtspServerConfig.builder().writeTimeoutMs(ms).build());
        }
    }

    @Test
    void publisherRecvBufferRoundTrips() {
        assertTrue(RtspServerConfig.builder().build().publisherRecvBuffer().isEmpty());
        for (long bytes : new long[] {0, 65_536, 268_435_456}) {
            RtspServerConfig c = RtspServerConfig.builder().publisherRecvBuffer(bytes).build();
            assertEquals(bytes, c.publisherRecvBuffer().orElseThrow());
            assertTrue(c.toString().contains("publisherRecvBuffer=" + bytes));
        }
        for (long bytes : new long[] {-1, 1, 65_535, 268_435_457}) {
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> RtspServerConfig.builder().publisherRecvBuffer(bytes).build());
            assertTrue(e.getMessage().contains("publisherRecvBuffer"), e.getMessage());
        }
    }

    @Test
    void readerSendBufferRoundTrips() {
        assertTrue(RtspServerConfig.builder().build().readerSendBuffer().isEmpty());
        for (long bytes : new long[] {0, 65_536, 268_435_456}) {
            RtspServerConfig c = RtspServerConfig.builder().readerSendBuffer(bytes).build();
            assertEquals(bytes, c.readerSendBuffer().orElseThrow());
            assertTrue(c.toString().contains("readerSendBuffer=" + bytes));
        }
        for (long bytes : new long[] {-1, 1, 65_535, 268_435_457}) {
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> RtspServerConfig.builder().readerSendBuffer(bytes).build());
            assertTrue(e.getMessage().contains("readerSendBuffer"), e.getMessage());
        }
    }

    @Test
    void serverStatsRecordRoundTrips() {
        ServerStats s = new ServerStats(1L, 2L, 3L, 4L, 5L, 6L, 7L, 8L, 9L, 10L);
        assertEquals(1L, s.activeSessions());
        assertEquals(2L, s.totalRtpPacketsSent());
        assertEquals(3L, s.totalRtpBytesSent());
        assertEquals(4L, s.mounts());
        assertEquals(5L, s.activePublishers());
        assertEquals(6L, s.totalRtpPacketsReceived());
        assertEquals(7L, s.totalRtpBytesReceived());
        assertEquals(8L, s.connectionsResetUndelivered());
        assertEquals(9L, s.writeTimeouts());
        assertEquals(10L, s.connectionsResetSendMemory());
    }

    @Test
    void mountStatsRecordRoundTrips() {
        MountStats m = new MountStats(10L, 20L, 30L, 40L);
        assertEquals(10L, m.bytesPushed());
        assertEquals(20L, m.packetsPushed());
        assertEquals(30L, m.peerCount());
        assertEquals(40L, m.framesDroppedTotal());
    }
}
