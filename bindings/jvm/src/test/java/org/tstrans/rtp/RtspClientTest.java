package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.*;
import org.junit.jupiter.api.Test;

/**
 * Offline surface tests for the RTSP client. Mirrors
 * tst-py's {@code tests/test_rtsp_client.py}. No live RTSP server — the live
 * RtspClient↔RtspServer loopback is {@link RtspServerClientLoopbackTest}.
 */
class RtspClientTest {
    // ---- enums ----
    @Test void transportPrefMembers() {
        assertArrayEquals(
            new TransportPref[]{TransportPref.AUTO, TransportPref.UDP, TransportPref.TCP},
            TransportPref.values());
    }
    @Test void digestAlgorithmMembers() {
        assertArrayEquals(
            new DigestAlgorithm[]{DigestAlgorithm.MD5, DigestAlgorithm.SHA256},
            DigestAlgorithm.values());
    }
    @Test void rtspVersionMembers() {
        assertArrayEquals(
            new RtspVersion[]{RtspVersion.V1_0, RtspVersion.V2_0},
            RtspVersion.values());
    }

    // ---- BasicAuth ----
    @Test void basicAuthExposesUserAndRealm() {
        var a = new BasicAuth("alice", "hunter2");
        assertEquals("alice", a.user());
        assertTrue(a.realm().isEmpty());
        var b = new BasicAuth("alice", "hunter2", "myrealm");
        assertEquals("myrealm", b.realm().orElseThrow());
    }
    @Test void basicAuthToStringRedactsPassword() {
        var a = new BasicAuth("alice", "topsecret");
        var s = a.toString();
        assertTrue(s.contains("alice"));
        assertFalse(s.contains("topsecret"));
        assertTrue(s.contains("<redacted>"));
    }
    @Test void basicAuthHasNoPublicPasswordAccessor() {
        for (var method : BasicAuth.class.getMethods()) {
            assertNotEquals("password", method.getName(),
                "BasicAuth must not expose a public password accessor");
        }
    }

    // ---- DigestAuth ----
    @Test void digestAuthDefaultsToMd5() {
        var a = new DigestAuth("bob", "x");
        assertEquals("bob", a.user());
        assertEquals(DigestAlgorithm.MD5, a.algorithm());
    }
    @Test void digestAuthAcceptsSha256() {
        var a = new DigestAuth("bob", "x", DigestAlgorithm.SHA256);
        assertEquals(DigestAlgorithm.SHA256, a.algorithm());
    }
    @Test void digestAuthToStringRedactsPassword() {
        var a = new DigestAuth("bob", "topsecret", DigestAlgorithm.SHA256);
        var s = a.toString();
        assertTrue(s.contains("bob"));
        assertFalse(s.contains("topsecret"));
        assertTrue(s.contains("<redacted>"));
    }
    @Test void digestAuthHasNoPublicPasswordAccessor() {
        for (var method : DigestAuth.class.getMethods()) {
            assertNotEquals("password", method.getName(),
                "DigestAuth must not expose a public password accessor");
        }
    }

    // ---- RtspClientConfig ----
    @Test void theNewSettingsAreEmptyUntilSet() {
        var unset = RtspClientConfig.of("rtsp://h/p");
        assertEquals(java.util.OptionalLong.empty(), unset.keepaliveIntervalMs());
        assertEquals(java.util.OptionalLong.empty(), unset.connectTimeoutMs());
        assertEquals(java.util.OptionalLong.empty(), unset.requestTimeoutMs());
        assertEquals(java.util.Optional.empty(), unset.userAgent());
        var set = RtspClientConfig.builder("rtsp://h/p").keepaliveIntervalMs(200)
            .connectTimeoutMs(3_000).requestTimeoutMs(4_000).userAgent("example-agent/1").build();
        assertEquals(java.util.OptionalLong.of(200), set.keepaliveIntervalMs());
        assertEquals(java.util.OptionalLong.of(3_000), set.connectTimeoutMs());
        assertEquals(java.util.OptionalLong.of(4_000), set.requestTimeoutMs());
        assertEquals(java.util.Optional.of("example-agent/1"), set.userAgent());
        assertTrue(set.toString().contains("keepaliveIntervalMs=200"), set.toString());
    }
    @Test void aZeroIntervalIsRefused() {
        for (long v : new long[] {0, -1}) {
            assertThrows(IllegalArgumentException.class,
                () -> RtspClientConfig.builder("rtsp://h/p").keepaliveIntervalMs(v).build());
            assertThrows(IllegalArgumentException.class,
                () -> RtspClientConfig.builder("rtsp://h/p").connectTimeoutMs(v).build());
            assertThrows(IllegalArgumentException.class,
                () -> RtspClientConfig.builder("rtsp://h/p").requestTimeoutMs(v).build());
        }
    }
    @Test void anIntervalWithKeepaliveOffIsRefused() {
        var b = RtspClientConfig.builder("rtsp://h/p").keepaliveIntervalMs(200).keepalive(false);
        IllegalArgumentException e = assertThrows(IllegalArgumentException.class, b::build);
        assertTrue(e.getMessage().contains("keepalive"), e.getMessage());
    }
    @Test void aNullUserAgentIsRefused() {
        assertThrows(NullPointerException.class,
            () -> RtspClientConfig.builder("rtsp://h/p").userAgent(null));
    }
    @Test void configDefaults() {
        var cfg = RtspClientConfig.of("rtsp://127.0.0.1:8554/live");
        assertEquals("rtsp://127.0.0.1:8554/live", cfg.url());
        assertTrue(cfg.auth().isEmpty());
        assertEquals(TransportPref.AUTO, cfg.transportPref());
        assertTrue(cfg.tlsRootCertsPem().isEmpty());
        assertTrue(cfg.keepalive());
        assertEquals(RtspVersion.V1_0, cfg.rtspVersion());
    }
    @Test void configAcceptsBasicAuth() {
        var a = new BasicAuth("alice", "x");
        var cfg = RtspClientConfig.builder("rtsp://h/p").auth(a).build();
        assertSame(a, cfg.auth().orElseThrow());
    }
    @Test void configAcceptsDigestAuth() {
        var a = new DigestAuth("bob", "x", DigestAlgorithm.SHA256);
        var cfg = RtspClientConfig.builder("rtsp://h/p").auth(a).build();
        assertSame(a, cfg.auth().orElseThrow());
    }
    @Test void configRejectsEmptyUrl() {
        var ex = assertThrows(IllegalArgumentException.class,
            () -> RtspClientConfig.of(""));
        assertTrue(ex.getMessage().contains("url must not be empty"));
    }
    @Test void configRejectsArbitraryAuth() {
        var ex = assertThrows(IllegalArgumentException.class,
            () -> RtspClientConfig.builder("rtsp://h/p").auth("alice:hunter2"));
        assertTrue(ex.getMessage().contains("auth must be"));
    }
    @Test void configAcceptsNullAuthExplicitly() {
        var cfg = RtspClientConfig.builder("rtsp://h/p").auth(null).build();
        assertTrue(cfg.auth().isEmpty());
    }
    @Test void configAcceptsTransportPref() {
        var cfg = RtspClientConfig.builder("rtsp://h/p")
            .transportPref(TransportPref.TCP).build();
        assertEquals(TransportPref.TCP, cfg.transportPref());
    }
    @Test void configAcceptsTlsPemBytes() {
        byte[] pem = "-----BEGIN CERTIFICATE-----\nMIID\n-----END CERTIFICATE-----\n"
            .getBytes(java.nio.charset.StandardCharsets.US_ASCII);
        var cfg = RtspClientConfig.builder("rtsps://h/p").tlsRootCertsPem(pem).build();
        assertArrayEquals(pem, cfg.tlsRootCertsPem().orElseThrow());
    }
    @Test void configToStringNamesTheServersKeysAndShowsNoValue() {
        // A key that is not the client's goes to the server and may hold a token under any
        // name: its name is shown and no value, nor a part without `=`.
        var cfg = RtspClientConfig.builder("rtsp://admin:hunter2@10.0.0.5:554/live"
            + "?token=T0KEN-A&authToken=T0KEN-B&channel=CHAN-C&transport=tcp&b4re-token").build();
        var s = cfg.toString();
        for (String hidden : new String[] {"hunter2", "T0KEN-A", "T0KEN-B", "CHAN-C", "b4re-token"}) {
            assertFalse(s.contains(hidden), s);
        }
        assertTrue(s.contains("rtsp://admin:<redacted>@10.0.0.5:554/live"
            + "?token=<redacted>&authToken=<redacted>&channel=<redacted>&transport=tcp&<redacted>"), s);
    }
    @Test void configToStringRedactsPemAndAuth() {
        var a = new BasicAuth("alice", "topsecret");
        var cfg = RtspClientConfig.builder("rtsp://h/p")
            .auth(a).tlsRootCertsPem("PEMBYTES".getBytes(java.nio.charset.StandardCharsets.US_ASCII)).build();
        var s = cfg.toString();
        assertFalse(s.contains("topsecret"));
        assertFalse(s.contains("PEMBYTES"));
        assertTrue(s.contains("<auth>"));
        assertTrue(s.contains("<bytes>"));
    }
    @Test void configTlsPemDefensivelyCopiedOnRead() {
        byte[] pem = "CERT".getBytes(java.nio.charset.StandardCharsets.US_ASCII);
        var cfg = RtspClientConfig.builder("rtsps://h/p").tlsRootCertsPem(pem).build();
        byte[] got = cfg.tlsRootCertsPem().orElseThrow();
        got[0] = 0x00;                                                 // mutate the returned copy
        assertArrayEquals(pem, cfg.tlsRootCertsPem().orElseThrow());   // internal state unchanged
    }

    // ---- RtspCancelHandle shape ----
    @Test void rtspCancelHandleImplementsAutoCloseable() {
        assertTrue(AutoCloseable.class.isAssignableFrom(RtspCancelHandle.class));
        assertDoesNotThrow(() -> RtspCancelHandle.class.getMethod("cancel"));
        assertDoesNotThrow(() -> RtspCancelHandle.class.getMethod("isCancelled"));
        assertDoesNotThrow(() -> RtspCancelHandle.class.getMethod("close"));
    }

    // ---- RtspStats ----
    @Test void rtspStatsComponentsRoundTrip() {
        var s = new RtspStats(1L, 2L, 5L, 6);
        assertEquals(1L, s.rrPacketsReceived());
        assertEquals(2L, s.srPacketsReceived());
        assertEquals(5L, s.interarrivalJitterUs());
        assertEquals(6, s.fractionLostQ8());
    }
    @Test void rtspStatsDefaultIsZero() {
        var s = new RtspStats(0L, 0L, 0L, 0);
        assertEquals(0L, s.rrPacketsReceived());
        assertEquals(0, s.fractionLostQ8());
    }

    // ---- RtspClient.connect (offline; no live server) ----
    @Test void connectIsStatic() throws Exception {
        var m = RtspClient.class.getMethod("connect", RtspClientConfig.class);
        assertTrue(java.lang.reflect.Modifier.isStatic(m.getModifiers()));
    }

    @org.junit.jupiter.api.Timeout(15)
    @Test void connectMalformedUrlThrowsProtocol() {
        var cfg = RtspClientConfig.of("not-a-url-at-all");
        var ex = assertThrows(org.tstrans.RtspException.class, () -> RtspClient.connect(cfg));
        assertEquals(org.tstrans.RtspException.Kind.PROTOCOL, ex.kind());
    }

    @org.junit.jupiter.api.Timeout(15)
    @Test void connectUrlErrorWithholdsAPasswordTail() {
        // A raw `?` in a numeric-prefix password puts its tail in the query.
        for (String url : new String[] {
                "rtsp://u:12345?secret-tail@cam/live", "rtsp://u:12345?transport=hunter2@host"}) {
            var ex = assertThrows(org.tstrans.RtspException.class,
                () -> RtspClient.connect(RtspClientConfig.of(url)));
            assertEquals(org.tstrans.RtspException.Kind.PROTOCOL, ex.kind());
            for (String text : new String[] {ex.getMessage(), ex.toString()}) {
                assertFalse(text.contains("secret-tail"), text);
                assertFalse(text.contains("hunter2"), text);
            }
        }
    }

    @org.junit.jupiter.api.Timeout(15)
    @Test void connectRtspsUrlWithClosedPortThrowsIo() {
        // Pre-TLS-wiring (before the tls feature was linked into tst-jni's
        // tst-rtp dependency), rtsps:// short-circuited to RtspError::Tls
        // before any network I/O. Now that the client actually dials TCP
        // first and only starts the rustls handshake once connected (see
        // RtspTlsTest for the live rtsps:// path), a closed port fails the
        // same way rtsp:// does -- instant ECONNREFUSED, same as
        // connectRefusedThrowsRtspError below.
        var cfg = RtspClientConfig.of("rtsps://127.0.0.1:9/live");
        var ex = assertThrows(org.tstrans.RtspException.class, () -> RtspClient.connect(cfg));
        assertTrue(java.util.EnumSet.of(
            org.tstrans.RtspException.Kind.IO,
            org.tstrans.RtspException.Kind.PROTOCOL,
            org.tstrans.RtspException.Kind.TIMEOUT).contains(ex.kind()),
            "unexpected kind: " + ex.kind());
    }

    @org.junit.jupiter.api.Timeout(15)
    @Test void connectRefusedThrowsRtspError() {
        // localhost + a closed port -> instant ECONNREFUSED on all platforms.
        var cfg = RtspClientConfig.of("rtsp://127.0.0.1:9/never");
        var ex = assertThrows(org.tstrans.RtspException.class, () -> RtspClient.connect(cfg));
        assertTrue(java.util.EnumSet.of(
            org.tstrans.RtspException.Kind.IO,
            org.tstrans.RtspException.Kind.PROTOCOL,
            org.tstrans.RtspException.Kind.TIMEOUT).contains(ex.kind()),
            "unexpected kind: " + ex.kind());
    }

    // ---- RtspSession surface ----
    @Test void rtspSessionExposesControlMethods() throws Exception {
        for (String m : new String[]{"pause","play","teardown","cancelHandle",
                "stats","isTornDown","close"}) {
            assertDoesNotThrow(() -> RtspSession.class.getMethod(m),
                "RtspSession missing " + m);
        }
        assertDoesNotThrow(() -> RtspSession.class.getMethod("intoDemuxReceiver"));
        assertDoesNotThrow(() ->
            RtspSession.class.getMethod("intoDemuxReceiver", org.tstrans.mpegts.DemuxerConfig.class));
        assertTrue(AutoCloseable.class.isAssignableFrom(RtspSession.class));
    }
}
