package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.*;
import static org.tstrans.TestSupport.freeUdpPort;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.tstrans.RtpException;
import org.tstrans.shells.CancelHandle;
import org.tstrans.shells.SocketStats;

/**
 * Ports are kernel-picked per test ({@code TestSupport.freeUdpPort()}): fixed
 * ports collided with other suites on the windows and macOS runners.
 */
class RtpTransportTest {

    @Test
    void senderConstructsStatsCancelClose() throws Exception {
        // UDP "connect" sets the default destination; no peer is required, so
        // construction succeeds with no receiver listening.
        int port = freeUdpPort();
        try (Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port)) {
            SocketStats st = s.socketStats();
            assertNotNull(st);
            assertEquals(0L, st.bytesSent());
            try (CancelHandle ch = s.cancelHandle()) {
                ch.cancel(); // idempotent, no throw
            }
        }
    }

    @Test
    void senderClosedThenSendThrowsIllegalState() throws Exception {
        int port = freeUdpPort();
        Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port);
        s.close();
        s.close(); // idempotent
        assertThrows(IllegalStateException.class, () -> s.send(new byte[] {0x47}));
    }

    @Test
    void senderMalformedUrlThrowsRtpUrl() {
        RtpException ex = assertThrows(RtpException.class, () -> Transport.fromUrl("not-a-url"));
        // 0.7.0: a URL-parse failure is URL, not the retired catch-all TRANSPORT.
        assertEquals(RtpException.Kind.URL, ex.kind());
    }

    @Test
    void senderNegativePktSizeThrowsIllegalArgument() throws Exception {
        int port = freeUdpPort();
        assertThrows(IllegalArgumentException.class,
            () -> Transport.fromUrl("rtp://127.0.0.1:" + port, -1, null));
    }

    @Test
    void senderPktSizeAboveCeilingThrowsRtpUrl() throws Exception {
        int port = freeUdpPort();
        try (Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port, 65424, null)) {
            assertNotNull(s.socketStats());
        }
        RtpException viaArg = assertThrows(RtpException.class,
            () -> Transport.fromUrl("rtp://127.0.0.1:" + port, 65612, null));
        assertEquals(RtpException.Kind.URL, viaArg.kind());
        assertTrue(viaArg.getMessage().contains("pkt_size"), viaArg.getMessage());
        assertTrue(viaArg.getMessage().contains("no larger than 65424"), viaArg.getMessage());
        RtpException viaUrl = assertThrows(RtpException.class,
            () -> Transport.fromUrl("rtp://127.0.0.1:" + port + "?pkt_size=65612"));
        assertEquals(RtpException.Kind.URL, viaUrl.kind());
        assertTrue(viaUrl.getMessage().contains("pkt_size"), viaUrl.getMessage());
        assertTrue(viaUrl.getMessage().contains("no larger than 65424"), viaUrl.getMessage());
    }

    @Test
    void pktSizeNotATsMultipleIsRefusedAtOpen() throws Exception {
        int port = freeUdpPort();
        for (int n : new int[] {188, 1316}) {
            try (Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port, n, null)) {
                assertNotNull(s.socketStats());
            }
        }
        for (int n : new int[] {0, 100, 200, 1000}) {
            RtpException ex = assertThrows(RtpException.class,
                () -> Transport.fromUrl("rtp://127.0.0.1:" + port, n, null), "pktSize " + n);
            assertEquals(RtpException.Kind.URL, ex.kind());
            assertTrue(ex.getMessage().contains("pkt_size"), ex.getMessage());
            assertTrue(ex.getMessage().contains("positive multiple of 188"), ex.getMessage());
        }
    }

    @Test
    void fromUrlKeepsTheUrlsPktSize() throws Exception {
        try (java.net.DatagramSocket peer =
                new java.net.DatagramSocket(new java.net.InetSocketAddress("127.0.0.1", 0))) {
            peer.setSoTimeout(5_000);
            String url = "rtp://127.0.0.1:" + peer.getLocalPort() + "?pkt_size=1504";
            // Eight TS packets: more than the 1316-byte default, as the URL allows.
            byte[] payload = new byte[1504];
            payload[0] = 0x47;
            try (Transport s = Transport.fromUrl(url)) {
                s.send(payload);
            }
            byte[] buf = new byte[2048];
            java.net.DatagramPacket d = new java.net.DatagramPacket(buf, buf.length);
            peer.receive(d);
            assertEquals(12 + 1504, d.getLength());
        }
    }

    @Test
    void fromUrlWithAPktSizeOverridesTheUrl() throws Exception {
        int port = freeUdpPort();
        try (Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port + "?pkt_size=1504", 188, null)) {
            RtpException ex = assertThrows(RtpException.class, () -> s.send(new byte[376]));
            assertEquals(RtpException.Kind.TOO_LARGE, ex.kind());
        }
    }

    @Test
    void senderSsrcOutOfRangeThrowsIllegalArgument() throws Exception {
        int port = freeUdpPort();
        assertThrows(IllegalArgumentException.class,
            () -> Transport.fromUrl("rtp://127.0.0.1:" + port, 1316, 0x1_0000_0000L));
    }

    @Test
    void receiverConstructsStatsCancelClose() throws Exception {
        // Bind to an ephemeral port; do NOT call recv() (it would block).
        try (RecvTransport r = RecvTransport.fromUrl("rtp://127.0.0.1:0")) {
            assertNotNull(r.socketStats());
            try (CancelHandle ch = r.cancelHandle()) {
                ch.cancel();
            }
        }
    }

    /**
     * A {@code close()} that lands between {@code cancelHandle()}'s open check and its native
     * finds no transport: {@code IllegalStateException}, never a handle born closed.
     */
    @Test
    void cancelHandleOnAClosedUnderneathRtpTransportThrows() throws Exception {
        int port = freeUdpPort();
        Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port);
        org.tstrans.TestSupport.closeUnderneath(s);
        try {
            IllegalStateException e = assertThrows(IllegalStateException.class, s::cancelHandle);
            assertEquals("Transport is closed", e.getMessage());
        } finally {
            org.tstrans.TestSupport.forgetKey(s);
        }
    }

    @Test
    void cancelHandleOnAClosedUnderneathRtpRecvTransportThrows() throws Exception {
        RecvTransport r = RecvTransport.fromUrl("rtp://127.0.0.1:0");
        org.tstrans.TestSupport.closeUnderneath(r);
        try {
            IllegalStateException e = assertThrows(IllegalStateException.class, r::cancelHandle);
            assertEquals("RecvTransport is closed", e.getMessage());
        } finally {
            org.tstrans.TestSupport.forgetKey(r);
        }
    }

    @Test
    void receiverClosedThenRecvThrowsIllegalState() throws Exception {
        RecvTransport r = RecvTransport.fromUrl("rtp://127.0.0.1:0");
        r.close();
        assertThrows(IllegalStateException.class, r::recv);
    }

    @Test
    void receiverMalformedUrlThrowsRtpUrl() {
        RtpException ex = assertThrows(RtpException.class, () -> RecvTransport.fromUrl("not-a-url"));
        // 0.7.0: a URL-parse failure is URL, not the retired catch-all TRANSPORT.
        assertEquals(RtpException.Kind.URL, ex.kind());
    }

    @Test
    void receiverRejectsPktSizeQuery() {
        RtpException ex = assertThrows(RtpException.class,
                () -> RecvTransport.fromUrl("rtp://127.0.0.1:0?pkt_size=1316"));
        assertTrue(ex.getMessage().contains("send-side knob"),
                "teaching text expected, got: " + ex.getMessage());
    }

    @Test
    void receiverRecvDeadlineRaisesBackpressureKind() throws Exception {
        // `?recv_timeout=<ms>` arms a persistent recv deadline (wired by
        // RtpRecvTransport::listen_with). A quiet socket (no sender) must throw
        // RtpException(BACKPRESSURE) once the deadline expires — distinct from
        // TRANSPORT, since the receiver stays open and usable (retry recv() again).
        int port = freeUdpPort();
        try (RecvTransport r = RecvTransport.fromUrl("rtp://127.0.0.1:" + port + "?recv_timeout=200")) {
            RtpException ex = assertThrows(RtpException.class, r::recv);
            assertEquals(RtpException.Kind.BACKPRESSURE, ex.kind());
            // The receiver is still alive after a BACKPRESSURE — a second recv on the
            // same (still-quiet) socket raises TIMEOUT again, not TRANSPORT.
            RtpException ex2 = assertThrows(RtpException.class, r::recv);
            assertEquals(RtpException.Kind.BACKPRESSURE, ex2.kind());
        }
    }

    /** Build a single 188-byte MPEG-TS packet (0x47 sync byte + filler). The
     *  RTP recv path enforces MP2T shape (188-byte aligned, 0x47-prefixed) and
     *  silently drops anything else — see {@code is_valid_mp2t_payload} in
     *  {@code tst-rtp/src/transport/recv.rs} — so tests exercising real delivery
     *  through {@link RecvTransport#recv} must use TS-shaped payloads, not
     *  arbitrary bytes. */
    private static byte[] tsPacket(byte filler) {
        byte[] pkt = new byte[188];
        pkt[0] = 0x47;
        java.util.Arrays.fill(pkt, 1, pkt.length, filler);
        return pkt;
    }

    @Test
    void recvPerCallTimeoutRaisesTimeoutThenDeliversRealBytes() throws Exception {
        // No `?recv_timeout=` URL knob here — the deadline comes solely from
        // the per-call `recv(Integer)` argument. Sender and receiver share one
        // reserved port.
        int port = freeUdpPort();
        try (RecvTransport r = RecvTransport.fromUrl("rtp://127.0.0.1:" + port)) {
            RtpException ex = assertThrows(RtpException.class, () -> r.recv(200));
            assertEquals(RtpException.Kind.BACKPRESSURE, ex.kind());

            // The receiver stays alive after a BACKPRESSURE (retryable): a real send
            // must be delivered on a subsequent recv(timeoutMs) call.
            byte[] sent = tsPacket((byte) 0xAB);
            try (Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port)) {
                s.send(sent);
            }
            byte[] received = r.recv(2000);
            assertArrayEquals(sent, received);
        }
    }

    @Test
    @Timeout(10)
    void recvNullTimeoutBlocksLikeNoArgRecv() throws Exception {
        // `recv((Integer) null)` must behave exactly like `recv()`: block past
        // a short delay rather than expiring, then return the delivered bytes.
        // The send is delayed on another thread so a bug that flattened `null`
        // to a short numeric deadline (instead of the -1 "block forever"
        // sentinel) would surface as a spurious TIMEOUT instead of silently
        // passing on an already-buffered datagram.
        //
        // A generous persistent `?recv_timeout=4000` backstop bounds the native
        // call itself: `recv((Integer) null)` maps to the untimed `recv_bytes`
        // path, which still honors this URL-armed deadline (same mechanism
        // `nRecv`'s existing tests exercise). The 300 ms delayed send clears
        // comfortably inside the 4 s window, so this still proves null doesn't
        // flatten to a short deadline — but if a real bug or a lost packet ever
        // left nothing to receive, the call throws RtpException(BACKPRESSURE) loudly
        // after 4 s instead of parking forever. @Timeout(5) alone is NOT a
        // sufficient guard here: it cannot interrupt a thread blocked in a
        // native socket read, so an unbounded native call guarded only by
        // @Timeout is a real, unkillable-hang risk in CI (this exact class of
        // bug pinned a Gradle daemon for 44 minutes during this test's
        // development — see task-D2-report.md). Sender and receiver share one
        // reserved port.
        int port = freeUdpPort();
        try (RecvTransport r = RecvTransport.fromUrl("rtp://127.0.0.1:" + port + "?recv_timeout=4000")) {
            byte[] sent = tsPacket((byte) 0xCD);
            Thread sender = new Thread(() -> {
                try {
                    Thread.sleep(300);
                    try (Transport s = Transport.fromUrl("rtp://127.0.0.1:" + port)) {
                        s.send(sent);
                    }
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            sender.setDaemon(true);
            sender.start();

            byte[] received = r.recv((Integer) null);
            assertArrayEquals(sent, received);
            sender.join(2_000);
        }
    }
}
