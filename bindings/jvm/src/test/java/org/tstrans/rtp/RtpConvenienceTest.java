package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.*;
import static org.tstrans.TestSupport.freeUdpPort;
import static org.tstrans.TestSupport.roundtripConfig;
import static org.tstrans.TestSupport.syntheticH264Idr;

import java.net.DatagramSocket;
import java.net.InetSocketAddress;
import org.junit.jupiter.api.Test;
import org.tstrans.shells.MuxSender;
import org.tstrans.shells.DemuxReceiver;
import org.tstrans.shells.TransportStats;

/**
 * Standalone (non-live) unit tests for the RTP convenience wrappers. The live
 * MuxSender→RTP→DemuxReceiver cross-binding parity proof is in
 * {@link RtpMuxDemuxLoopbackTest}; this class covers construction, closed-state,
 * stats shape, and the push path.
 *
 * <p>Each {@code MuxSender} targets a port held open by a throwaway
 * {@link DatagramSocket} peer for the duration of the push. This is required on
 * Linux: an {@code rtp://} sender uses a <em>connected</em> UDP socket, and a
 * connected send to a port with no listener fails with {@code ECONNREFUSED}
 * (the kernel surfaces the ICMP port-unreachable). With a bound peer the send
 * succeeds, so the push and the resulting muxer stats are genuinely exercised.
 */
class RtpConvenienceTest {

    /** Bind a throwaway UDP peer on 127.0.0.1 and return it (caller closes). */
    private static DatagramSocket peer() throws Exception {
        return new DatagramSocket(new InetSocketAddress("127.0.0.1", 0));
    }


    @Test
    void muxSenderConstructsPushesAndReportsStats() throws Exception {
        try (DatagramSocket peer = peer()) {
            String url = "rtp://127.0.0.1:" + peer.getLocalPort();
            try (MuxSender s = MuxSender.open(url, roundtripConfig())) {
                assertTrue(s.isAlive());
                s.sendVideo(syntheticH264Idr(), 0L, true);
                s.sendVideo(syntheticH264Idr(), 3000L, true);

                TransportStats st = s.stats();
                assertNotNull(st);
                assertNotNull(st.socketStats());
                assertNotNull(st.muxerStats());
                // The muxer emitted at least the PAT/PMT + video PES packets.
                assertTrue(st.muxerStats().tsPacketsEmitted() > 0,
                    "muxer should have emitted TS packets after two video sends");

                assertTrue(s.videoHandle().isPresent());
                assertTrue(s.klvHandle().isEmpty());
                assertTrue(s.dataHandle().isEmpty());
            }
        }
    }

    @Test
    void muxSenderWithExplicitPktSize() throws Exception {
        try (DatagramSocket peer = peer()) {
            String url = "rtp://127.0.0.1:" + peer.getLocalPort();
            // pkt_size counts the TS payload of one datagram (two TS packets
            // here); the 12-byte RTP header is added on top.
            try (MuxSender s = MuxSender.open(url + "?pkt_size=376", roundtripConfig())) {
                assertTrue(s.isAlive());
                s.sendVideo(syntheticH264Idr(), 0L, true);
            }
        }
    }

    @Test
    void muxSenderSendsOnePacketPerDatagramAtPktSize188() throws Exception {
        try (DatagramSocket peer = peer()) {
            peer.setSoTimeout(5_000);
            String url = "rtp://127.0.0.1:" + peer.getLocalPort();
            // pkt_size=188 is one TS packet of payload: each datagram is the
            // 12-byte RTP header and one packet.
            try (MuxSender s = MuxSender.open(url + "?pkt_size=188", roundtripConfig())) {
                s.sendVideo(syntheticH264Idr(), 0L, true);
                long sends = s.stats().socketStats().packetsSent();
                assertTrue(sends > 0, "the muxer output was sent");
                byte[] buf = new byte[2048];
                for (long i = 0; i < sends; i++) {
                    java.net.DatagramPacket d = new java.net.DatagramPacket(buf, buf.length);
                    peer.receive(d);
                    assertEquals(200, d.getLength(), "datagram " + i);
                    assertEquals(0x47, buf[12] & 0xFF, "a TS packet behind the RTP header");
                }
            }
        }
    }

    @Test
    void muxSenderRejectsNegativePktSize() {
        assertThrows(org.tstrans.RtpException.class,
            () -> MuxSender.open("rtp://127.0.0.1:5006?pkt_size=-1", roundtripConfig()));
    }

    @Test
    void muxSenderClosedStateThrows() throws Exception {
        MuxSender s = MuxSender.open("rtp://127.0.0.1:5007", roundtripConfig());
        s.close();
        assertFalse(s.isAlive());
        assertThrows(IllegalStateException.class, () -> s.sendVideo(syntheticH264Idr(), 0L, true));
        assertThrows(IllegalStateException.class, s::stats);
        s.close(); // idempotent
    }

    @Test
    void muxSenderRejectsBadUrl() {
        assertThrows(IllegalArgumentException.class,
            () -> MuxSender.open("not-a-url", roundtripConfig()));
    }

    // ── DemuxReceiver standalone (non-live) tests ──────────────────────────

    @Test
    void demuxReceiverConstructsAndReportsClosedState() throws Exception {
        DemuxReceiver rx = DemuxReceiver.open("rtp://127.0.0.1:" + freeUdpPort());
        assertTrue(rx.isAlive());
        // No sender → the receive counters are zero but the call succeeds.
        org.tstrans.shells.DemuxReceiverStats st = rx.stats();
        assertEquals(0, st.packetsReceived());
        assertEquals(0, st.bytesReceived());
        assertEquals(0, st.programMapsSeen());
        // Over rtp:// the RTP counters are there too, zero.
        assertEquals(java.util.Optional.of(new RtpStats(0, 0, 0)), rx.rtpStats());
        rx.close();
        assertFalse(rx.isAlive());
        // Nothing was ever demuxed; the counter stays readable after close.
        assertEquals(0, rx.tsBytesDemuxed());
        assertThrows(IllegalStateException.class, rx::stats);
        rx.close(); // idempotent
    }

    @Test
    void demuxReceiverRejectsBadUrl() {
        assertThrows(IllegalArgumentException.class,
            () -> DemuxReceiver.open("not-a-url"));
    }

    @Test
    void demuxReceiverWithConfig() throws Exception {
        org.tstrans.mpegts.DemuxerConfig cfg =
            org.tstrans.mpegts.DemuxerConfig.builder().build();
        try (DemuxReceiver rx = DemuxReceiver.open("rtp://127.0.0.1:" + freeUdpPort(), cfg)) {
            assertTrue(rx.isAlive());
        }
    }
}
