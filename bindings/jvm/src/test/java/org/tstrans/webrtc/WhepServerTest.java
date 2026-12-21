package org.tstrans.webrtc;

import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.Inet4Address;
import java.net.InetSocketAddress;
import java.time.Duration;
import java.util.Optional;
import java.util.concurrent.CountDownLatch;
import static org.junit.jupiter.api.Assertions.*;
import static org.tstrans.TestSupport.hostPort;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.condition.EnabledIfSystemProperty;
import org.tstrans.WebrtcException;

class WhepServerTest {
    /** A minimal Annex-B access unit: SPS, PPS and an IDR slice header. */
    static byte[] tinyIdrAu() {
        return new byte[] {
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, (byte) 0xe9, 0x40,
            0, 0, 0, 1, 0x68, (byte) 0xce, 0x38, (byte) 0x80,
            0, 0, 0, 1, 0x65, (byte) 0x88, (byte) 0x84, 0x00, 0x33,
        };
    }

    @Test @Timeout(15)
    void localAddrAndMediaAddrAreInetSocketAddresses() throws Exception {
        WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
        for (InetSocketAddress a : new InetSocketAddress[] {s.localAddr(), s.mediaAddr()}) {
            assertInstanceOf(Inet4Address.class, a.getAddress());
            assertEquals("127.0.0.1", a.getAddress().getHostAddress());
            assertTrue(a.getPort() > 0, "the kernel's port for :0");
        }
        s.close();
        assertThrows(IllegalStateException.class, s::localAddr);
        assertThrows(IllegalStateException.class, s::mediaAddr);
    }

    /** The media address is the UDP socket's, not the signalling one's. */
    @Test
    void mediaAddrIsTheMediaSocketsAddress() throws Exception {
        int signalling;
        int media;
        do {
            try (java.net.ServerSocket probe = new java.net.ServerSocket(0)) {
                signalling = probe.getLocalPort();
            }
            media = org.tstrans.TestSupport.freeUdpPort();
        } while (signalling == media);
        try (WhepServer s = WhepServer.bind(
                "whep://127.0.0.1:" + signalling + "?media_port=" + media)) {
            assertEquals(signalling, s.localAddr().getPort());
            assertEquals(media, s.mediaAddr().getPort());
        }
    }

    /** The record of a viewer that has not connected: no address, no time connected. */
    @Test
    void sessionStatsAreEmptyBeforeConnect() {
        SessionStats before = SessionStats.fromNative("s1", "/cam", null, "new", -1L,
            0, 0, 0, 0, 0, 0, 0, 0, false);
        assertEquals(Optional.empty(), before.remoteAddr());
        assertEquals(Optional.empty(), before.connectedFor());
        assertEquals("new", before.iceState());
        SessionStats after = SessionStats.fromNative("s1", "/cam",
            new byte[] {(byte) 192, 0, 2, 7, 0x13, (byte) 0x88}, "connected", 1_500_000_000L,
            1, 2, 3, 4, 5, 6, 7, 8, true);
        assertEquals(Optional.of(new InetSocketAddress("192.0.2.7", 5000)), after.remoteAddr());
        assertEquals(Optional.of(Duration.ofMillis(1500)), after.connectedFor());
        assertEquals(7L, after.dcMessagesDropped());
        assertEquals(8L, after.klvDcSkippedUnopened());
        assertTrue(after.dataChannelOpen());
        assertFalse(before.dataChannelOpen());
    }

    @Test @Timeout(15)
    void setMaxViewersTakesZeroTo64AndRefusesAbove() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0")) {
            s.setMaxViewers(0);
            s.setMaxViewers(64);
            WebrtcException e = assertThrows(WebrtcException.class, () -> s.setMaxViewers(65));
            assertEquals(WebrtcException.Kind.SERVER, e.kind());
            assertTrue(e.getMessage().contains(
                "invalid server config: max_viewers must be 0 to 64; got 65"), e.getMessage());
            assertEquals(WebrtcException.Kind.SERVER, assertThrows(WebrtcException.class,
                () -> s.setMaxViewers(Integer.MAX_VALUE)).kind());
            assertThrows(IllegalArgumentException.class, () -> s.setMaxViewers(-1));
        }
    }

    @Test @Timeout(15)
    void endSessionsCountsZeroOnAnEmptyMountAndRefusesAnUnknownPath() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            assertEquals(0, s.endSessions("/cam"));
            assertEquals(WebrtcException.Kind.MOUNT, assertThrows(WebrtcException.class,
                () -> s.endSessions("/nope")).kind());
            assertThrows(NullPointerException.class, () -> s.endSessions(null));
        }
    }

    @Test @Timeout(15)
    void theViewerCallsAfterStopAreClosedAndAfterCloseIllegalState() throws Exception {
        WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
        s.addMount("/cam", MountConfig.defaults()).close();
        s.stop();
        assertEquals(WebrtcException.Kind.CLOSED, assertThrows(WebrtcException.class,
            () -> s.setMaxViewers(4)).kind());
        assertEquals(WebrtcException.Kind.CLOSED, assertThrows(WebrtcException.class,
            () -> s.endSessions("/cam")).kind());
        s.close();
        assertThrows(IllegalStateException.class, () -> s.setMaxViewers(4));
        assertThrows(IllegalStateException.class, () -> s.endSessions("/cam"));
    }

    /** On a server whose media thread has ended: what {@code stop()} leaves. */
    private static void assertTheCallsThatNeedTheMediaThreadAreClosed(WhepServer s) {
        assertEquals(WebrtcException.Kind.CLOSED, assertThrows(WebrtcException.class,
            () -> s.addMount("/new", MountConfig.defaults())).kind());
        assertEquals(WebrtcException.Kind.CLOSED, assertThrows(WebrtcException.class,
            () -> s.setMaxViewers(4)).kind());
        assertEquals(WebrtcException.Kind.CLOSED, assertThrows(WebrtcException.class,
            () -> s.endSessions("/cam")).kind());
        assertEquals(WebrtcException.Kind.CLOSED, assertThrows(WebrtcException.class,
            () -> s.endSessions("/nope")).kind());
        // A mount can still be taken out: nothing is left to close.
        assertDoesNotThrow(() -> s.removeMount("/cam"));
        assertEquals(0L, s.stats().mounts());
    }

    @Test @Timeout(15)
    void afterAStopTheCallsThatNeedTheMediaThreadAreClosed() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0")) {
            s.addMount("/cam", MountConfig.defaults()).close();
            s.stop();
            assertTheCallsThatNeedTheMediaThreadAreClosed(s);
        }
    }

    @Test @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void afterTheMediaThreadDiesTheCallsThatNeedItAreClosedAsAfterAStop() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            // In a jni-test-hooks build the media thread holds on this datagram
            // until a push is queued, then ends by a panic outside every guard.
            byte[] marker = "\u0080tsthookthreadpanic".getBytes(
                java.nio.charset.StandardCharsets.ISO_8859_1);
            try (DatagramSocket d = new DatagramSocket()) {
                d.send(new DatagramPacket(marker, marker.length, s.mediaAddr()));
            }
            long deadline = System.nanoTime() + 5_000_000_000L;
            while (true) {
                try {
                    m.pushVideo(tinyIdrAu(), 0L, true);
                } catch (WebrtcException e) {
                    assertEquals(WebrtcException.Kind.CLOSED, e.kind());
                    break;
                }
                assertTrue(System.nanoTime() < deadline, "the media thread did not end");
                Thread.sleep(1);
            }
            assertEquals(0L, s.stats().activeSessions());
            assertTheCallsThatNeedTheMediaThreadAreClosed(s);
        }
    }

    /** Sends a datagram to the server's media socket. */
    private static void sendToMedia(WhepServer s, String data) throws Exception {
        byte[] b = data.getBytes(java.nio.charset.StandardCharsets.ISO_8859_1);
        try (DatagramSocket d = new DatagramSocket()) {
            d.send(new DatagramPacket(b, b.length, s.mediaAddr()));
        }
    }

    @Test @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void endSessionsWaitsForTheMediaThreadWithoutHoldingTheServer() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            for (int round = 0; ; round++) {
                // In a jni-test-hooks build the media thread sleeps 3 s on this
                // datagram, past the 2 s an endSessions waits for it.
                sendToMedia(s, "\u0080tsthookstall");
                Thread.sleep(200);
                CountDownLatch calling = new CountDownLatch(1);
                long[] times = new long[2];
                Object[] got = new Object[1];
                Thread t = new Thread(() -> {
                    calling.countDown();
                    times[0] = System.nanoTime();
                    try {
                        got[0] = s.endSessions("/cam");
                    } catch (WebrtcException e) {
                        got[0] = e;
                    }
                    times[1] = System.nanoTime();
                });
                t.start();
                calling.await();
                Thread.sleep(300);
                ServerStats stats = s.stats();
                var sessions = m.sessions();
                long answered = System.nanoTime();
                t.join();
                if (got[0] instanceof WebrtcException e && e.kind() == WebrtcException.Kind.SERVER) {
                    assertEquals(0L, stats.activeSessions());
                    assertTrue(sessions.isEmpty());
                    assertTrue(answered < times[1], "the getters waited for endSessions");
                    assertTrue(answered - times[0] < 1_500_000_000L,
                        "the getters waited for endSessions");
                    return;
                }
                // The stall began after the call, which was answered: that
                // says nothing here. Wait out the stall and go again.
                assertTrue(round < 2,
                    "endSessions never waited for the stalled media thread: " + got[0]);
                Thread.sleep(3500);
            }
        }
    }

    @Test @Timeout(15)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void thePanicCountersCountApart() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0")) {
            // In a jni-test-hooks build this datagram panics while it is
            // matched to a session, which closes nothing.
            sendToMedia(s, "\u0080tsthookclassify");
            long deadline = System.nanoTime() + 5_000_000_000L;
            ServerStats st;
            while (true) {
                st = s.stats();
                if (st.datagramsPanicked() + st.sessionsEndedPanic() > 0) {
                    break;
                }
                assertTrue(System.nanoTime() < deadline, "the datagram was never counted");
                Thread.sleep(1);
            }
            assertEquals(1L, st.datagramsPanicked());
            assertEquals(0L, st.sessionsEndedPanic());
        }
    }

    @Test @Timeout(15)
    void bindMountPushStatsRemove() throws Exception {
        try (WhepServer s = WhepServer.bind(new WhepServerConfig("whep://127.0.0.1:0"))) {
            assertNotEquals(0, s.localAddr().getPort(), "the kernel-picked port is reported");
            assertEquals(0L, s.stats().mounts());

            try (MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
                assertEquals("/cam", m.mountPath());
                m.pushVideo(tinyIdrAu(), 0L, true);
                assertEquals(1L, s.stats().mounts());
                assertEquals(1L, m.stats().framesPushed());
                assertEquals(1L, m.stats().keyframesPushed());
                assertEquals(0L, m.stats().viewers());
                assertTrue(m.sessions().isEmpty());
                s.removeMount("/cam");
                assertEquals(0L, s.stats().mounts());
            }
        }
    }

    /**
     * Neither trickle ICE nor ICE restart is supported; a client that sees
     * PATCH in the method list switches to trickle and then needs an ETag.
     */
    @Test @Timeout(15)
    void preflightDoesNotAdvertisePatch() throws Exception {
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0")) {
            HttpClient client = HttpClient.newBuilder().version(HttpClient.Version.HTTP_1_1).build();
            HttpRequest req = HttpRequest.newBuilder(URI.create("http://" + hostPort(s.localAddr()) + "/cam"))
                    .method("OPTIONS", HttpRequest.BodyPublishers.noBody())
                    .build();
            HttpResponse<Void> resp = client.send(req, HttpResponse.BodyHandlers.discarding());
            assertEquals(204, resp.statusCode());
            assertEquals(
                    "POST, DELETE, OPTIONS",
                    resp.headers().firstValue("Access-Control-Allow-Methods").orElse(null));
        }
    }

    @Test @Timeout(15)
    void defaultsMirrorTheRustDefaults() {
        MountConfig d = MountConfig.defaults();
        assertEquals(MountKind.ELEMENTARY, d.kind());
        assertEquals(org.tstrans.mpegts.VideoCodec.H264, d.video());
        assertEquals(AudioPolicy.DROP, d.audio());
        assertEquals(KlvCarriage.SEI_AND_DATA_CHANNEL, d.klv());
        assertEquals(64 * 1024, d.seiBudgetBytes());
        assertEquals(2048, d.viewerQueuePackets());
    }

    @Test @Timeout(15)
    void stopIsIdempotentAndCloseAfterStopIsFine() throws Exception {
        WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
        s.stop();
        s.stop();
        s.close();
        s.close();
    }

    @Test @Timeout(15)
    void useAfterCloseThrowsIllegalState() throws Exception {
        WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
        MountHandle m = s.addMount("/cam", MountConfig.defaults());
        s.close();
        assertThrows(IllegalStateException.class, s::stats);
        assertThrows(IllegalStateException.class, s::localAddr);
        assertThrows(IllegalStateException.class, s::stop);
        assertThrows(IllegalStateException.class,
            () -> s.addMount("/other", MountConfig.defaults()));
        m.close();
        assertThrows(IllegalStateException.class, m::stats);
        assertThrows(IllegalStateException.class, () -> m.pushVideo(tinyIdrAu(), 0L, true));
    }

    @Test @Timeout(15)
    void mountConfigRejectsNulls() {
        assertThrows(NullPointerException.class, () -> new WhepServerConfig(null));
        assertThrows(NullPointerException.class,
            () -> new MountConfig(null, org.tstrans.mpegts.VideoCodec.H264, AudioPolicy.DROP,
                KlvCarriage.SEI_ONLY, 1024, 64));
    }
}
