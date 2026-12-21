package org.tstrans.shells;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.condition.EnabledOnOs;
import org.junit.jupiter.api.condition.OS;
import org.tstrans.TcpException;
import org.tstrans.TestSupport;

/**
 * {@code finish()} of a {@code tcp://} sender throws {@code BROKEN} when the close could not
 * deliver what the sends accepted: here the receiver reads nothing and resets the connection
 * 50 ms into the close, so what the sender's kernel held is lost.
 *
 * <p>Linux only: there the kernel counts the bytes it holds unsent; elsewhere the close knows of
 * the loss only when the last send met a full buffer. The close itself is tested on every
 * platform in the tst-tcp crate.
 */
@EnabledOnOs(OS.LINUX)
class SenderTcpCloseTest {
    private static final int BUNDLE = 1316;
    private static final long WAIT_MS = TestSupport.scaledMs(20_000);

    @Test
    @Timeout(60)
    void finishThrowsWhenTheReceiverResetsDuringTheClose() throws Exception {
        CountDownLatch closing = new CountDownLatch(1);
        try (ServerSocket server = new ServerSocket()) {
            // Before bind, so the accepted connection advertises 4 KiB.
            server.setReceiveBufferSize(4096);
            server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 1);
            Thread peer = new Thread(() -> {
                try (Socket s = server.accept()) {
                    closing.await(WAIT_MS, TimeUnit.MILLISECONDS);
                    Thread.sleep(50);
                    s.setSoLinger(true, 0);
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            }, "tcp-close-peer");
            peer.setDaemon(true);
            peer.start();
            // 48 bundles fit the send buffer asked for, so no send waits.
            try (Sender s = Sender.open("tcp://127.0.0.1:" + server.getLocalPort() + "?sndbuf=256K")) {
                byte[] bundle = new byte[BUNDLE];
                for (int k = 0; k < BUNDLE; k += 188) {
                    bundle[k] = 0x47;
                    bundle[k + 1] = 0x1F;
                    bundle[k + 2] = (byte) 0xFF;
                    bundle[k + 3] = 0x10;
                }
                for (int i = 0; i < 48; i++) s.sendBytes(bundle);
                s.flush();
                closing.countDown();
                long t0 = System.nanoTime();
                TcpException e = assertThrows(TcpException.class, s::finish);
                long tookMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
                System.out.println("finish took " + tookMs + " ms and threw " + e);
                assertEquals(TcpException.Kind.BROKEN, e.kind());
                assertTrue(
                        e.getMessage().contains("bytes the sender had not yet sent were lost"),
                        e.getMessage());
            }
            peer.join(WAIT_MS);
        }
    }
}
