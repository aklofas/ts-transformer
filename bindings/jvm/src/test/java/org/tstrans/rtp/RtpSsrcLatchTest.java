package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.tstrans.TestSupport.freeUdpPort;

import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.Test;
import org.tstrans.shells.Receiver;

/**
 * An {@code rtp://} receiving shell takes the packets of one SSRC at a time (RFC 3550
 * §3 tells sources apart by SSRC) and counts the others in
 * {@link RtpStats#ssrcRejected()}; the count closing the shell reads is kept.
 */
class RtpSsrcLatchTest {

    /** One RTP datagram (V=2, PT 33) of {@code ssrc} carrying seven TS packets. */
    private static byte[] sevenPackets(int ssrc, int seq) {
        ByteBuffer b = ByteBuffer.allocate(12 + 7 * 188);
        b.put((byte) 0x80).put((byte) 33).putShort((short) seq).putInt(seq * 3000).putInt(ssrc);
        for (int p = 0; p < 7; p++) {
            b.put((byte) 0x47).put((byte) 0x1F).put((byte) 0xFF).put((byte) 0x10);
            for (int i = 4; i < 188; i++) {
                b.put((byte) 0xFF);
            }
        }
        return b.array();
    }

    private static void send(DatagramSocket s, byte[] d, InetSocketAddress to) throws Exception {
        s.send(new DatagramPacket(d, d.length, to));
    }

    /**
     * Sender A is taken; sender B's two datagrams, sent between two of A's, are
     * dropped. Nothing reads the counters until after {@code close()}, so the count
     * that read finds is the one the close took from the native receiver: all three
     * counters of it.
     */
    @Test
    void aSecondSenderIsDroppedAndTheCloseKeepsTheCount() throws Exception {
        int port = freeUdpPort();
        InetSocketAddress to = new InetSocketAddress("127.0.0.1", port);
        Receiver rx = Receiver.open("rtp://127.0.0.1:" + port);
        AtomicLong received = new AtomicLong();
        Thread reader = new Thread(() -> {
            try {
                while (true) {
                    received.addAndGet(rx.recvBytes().length);
                }
            } catch (Exception closed) {
                // The close ends the receive.
            }
        });
        reader.setDaemon(true);
        reader.start();
        try (DatagramSocket a = new DatagramSocket(new InetSocketAddress("127.0.0.1", 0));
             DatagramSocket b = new DatagramSocket(new InetSocketAddress("127.0.0.1", 0))) {
            send(a, sevenPackets(0xA, 1), to);
            send(b, sevenPackets(0xB, 1), to);
            send(b, sevenPackets(0xB, 2), to);
            send(a, sevenPackets(0xA, 2), to);
            // More than one datagram's worth out means A's second was read, so B's
            // two, queued before it, were dropped by then.
            long deadline = System.nanoTime() + 10_000_000_000L;
            while (received.get() <= 7 * 188 && System.nanoTime() < deadline) {
                Thread.sleep(10);
            }
            assertTrue(received.get() > 7 * 188, "received " + received.get() + " bytes");
        } finally {
            rx.close();
        }
        reader.join(10_000);
        assertFalse(reader.isAlive());
        assertEquals(Optional.of(new RtpStats(0, 0, 2)), rx.rtpStats());
    }
}
