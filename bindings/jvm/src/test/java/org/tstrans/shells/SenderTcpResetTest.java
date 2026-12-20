package org.tstrans.shells;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.condition.EnabledOnOs;
import org.junit.jupiter.api.condition.OS;
import org.tstrans.BindingException;
import org.tstrans.TestSupport;

/**
 * A {@code tcp://} sender whose caller cancelled it resets the connection at {@code close()}
 * when bytes it wrote are still in the machine; every other end delivers every byte in order.
 * The peer's receive buffer is set before {@code bind}, so it stays 4 096 bytes and the
 * sender's bytes wait in the sender's kernel while the peer does not read.
 *
 * <p>Linux only: there the kernel holds the whole payload while the peer waits, and a test can
 * count it. What the binding adds, whose cancel is the caller's, does not depend on the
 * platform; the reset itself is tested on macOS and Windows in the tst-tcp crate.
 */
@EnabledOnOs(OS.LINUX)
class SenderTcpResetTest {
    private static final int BUNDLE = 1316;
    private static final long END_MS = TestSupport.scaledMs(20_000);

    /** {@code bundles} bundles of numbered TS packets: no two packets are alike. */
    private static byte[] numberedBundles(int bundles) {
        byte[] out = new byte[bundles * BUNDLE];
        for (int k = 0; k < out.length / 188; k++) {
            int off = k * 188;
            out[off] = 0x47;
            out[off + 1] = 0x1F;
            out[off + 2] = (byte) 0xFF;
            out[off + 3] = 0x10;
            out[off + 4] = (byte) (k >>> 24);
            out[off + 5] = (byte) (k >>> 16);
            out[off + 6] = (byte) (k >>> 8);
            out[off + 7] = (byte) k;
        }
        return out;
    }

    /**
     * One accepted connection whose reading starts only when told, then 8 KiB every 10 ms (or
     * at once). It records every byte, and how the read ended.
     */
    private static final class Peer implements AutoCloseable {
        private final ServerSocket server;
        private final CompletableFuture<Socket> conn = new CompletableFuture<>();
        private final CountDownLatch go = new CountDownLatch(1);
        private final AtomicLong read = new AtomicLong();
        private final ByteArrayOutputStream got = new ByteArrayOutputStream();
        /** The read's end: {@code null} for end of file, else what it threw. */
        private final CompletableFuture<IOException> end = new CompletableFuture<>();

        Peer(boolean slow) throws IOException {
            server = new ServerSocket();
            server.setReceiveBufferSize(4096);
            server.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 1);
            Thread t = new Thread(() -> run(slow), "tcp-reset-peer");
            t.setDaemon(true);
            t.start();
        }

        private void run(boolean slow) {
            try (Socket s = server.accept()) {
                conn.complete(s);
                go.await();
                InputStream in = s.getInputStream();
                byte[] buf = new byte[8 * 1024];
                int n;
                while ((n = in.read(buf)) >= 0) {
                    synchronized (got) {
                        got.write(buf, 0, n);
                    }
                    read.addAndGet(n);
                    if (slow) Thread.sleep(10);
                }
                end.complete(null);
            } catch (IOException e) {
                end.complete(e);
            } catch (InterruptedException e) {
                end.completeExceptionally(e);
            }
        }

        String url(String query) {
            return "tcp://127.0.0.1:" + server.getLocalPort() + query;
        }

        void go() {
            go.countDown();
        }

        /** The read's end: {@code null} for end of file, else what it threw. */
        IOException awaitEnd() throws Exception {
            return end.get(END_MS, TimeUnit.MILLISECONDS);
        }

        byte[] received() {
            synchronized (got) {
                return got.toByteArray();
            }
        }

        /**
         * On Linux, assert that bytes were still in the sender's kernel when its end returned:
         * what the peer has queued plus what it has read is fewer than {@code sent}. Elsewhere,
         * print it.
         */
        void assertKernelHeld(long sent, String what) throws Exception {
            int queued = conn.get(END_MS, TimeUnit.MILLISECONDS).getInputStream().available();
            long reached = queued + read.get();
            String line = "precondition " + what + ": sent " + sent + ", peer queued " + queued
                + ", peer read " + read.get();
            System.out.println(line);
            if (TestSupport.isLinux()) assertTrue(reached < sent, "precondition not met: " + line);
        }

        @Override public void close() throws IOException {
            go();
            server.close();
        }
    }

    /** A watchdog's sequence: the caller's cancel of a parked sender, then its close, resets. */
    @Test
    @Timeout(60)
    void aParkedSenderCancelledThenClosedResets() throws Exception {
        byte[] bundle = numberedBundles(1);
        try (Peer peer = new Peer(false);
             Sender s = Sender.open(peer.url("?sndbuf=4096"));
             CancelHandle h = s.cancelHandle()) {
            AtomicLong lastReturn = new AtomicLong(System.nanoTime());
            Thread watchdog = new Thread(() -> {
                long parked = TimeUnit.MILLISECONDS.toNanos(300);
                long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(END_MS);
                while (System.nanoTime() - lastReturn.get() < parked && System.nanoTime() < deadline) {
                    try {
                        Thread.sleep(10);
                    } catch (InterruptedException e) {
                        break;
                    }
                }
                h.cancel();
            }, "tcp-reset-watchdog");
            watchdog.setDaemon(true);
            watchdog.start();
            long sent = 0;
            try {
                while (true) {
                    s.sendBytes(bundle);
                    sent += bundle.length;
                    lastReturn.set(System.nanoTime());
                }
            } catch (BindingException e) {
                System.out.println("the send ended after " + sent + " bytes: " + e);
            }
            // A send that met the 100 ms write deadline throws before the
            // watchdog fires: the caller's cancel comes before the close
            // either way.
            h.cancel();
            watchdog.join();
            // Closing twice is safe: the try's closes after these do nothing.
            s.close();
            h.close();
            peer.go();
            IOException end = peer.awaitEnd();
            int read = peer.received().length;
            System.out.println("the peer read " + read + " of " + sent + " bytes, then " + end);
            assertTrue(end instanceof SocketException, "the peer's read ended with " + end + ", not a reset");
            assertTrue(read < sent, "the peer read " + read + " of " + sent + " bytes");
        }
    }

    /** An ordinary close, no cancel, delivers every byte in order. */
    @Test
    @Timeout(60)
    void aSenderClosedWithoutACancelDeliversEveryByte() throws Exception {
        byte[] payload = numberedBundles(399);
        try (Peer peer = new Peer(true); Sender s = Sender.open(peer.url(""))) {
            for (int off = 0; off < payload.length; off += BUNDLE) {
                byte[] b = new byte[BUNDLE];
                System.arraycopy(payload, off, b, 0, BUNDLE);
                s.sendBytes(b);
            }
            s.flush();
            s.close();
            peer.assertKernelHeld(payload.length, "close without a cancel");
            peer.go();
            IOException end = peer.awaitEnd();
            assertTrue(end == null, "the peer's read ended with " + end);
            assertArrayEquals(payload, peer.received());
        }
    }

    /** The first end wins: a cancel and a close after {@code finish()} abandon nothing. */
    @Test
    @Timeout(60)
    void aFinishedSenderCancelledThenClosedDeliversEveryByte() throws Exception {
        byte[] payload = numberedBundles(399);
        try (Peer peer = new Peer(true); Sender s = Sender.open(peer.url(""))) {
            for (int off = 0; off < payload.length; off += BUNDLE) {
                byte[] b = new byte[BUNDLE];
                System.arraycopy(payload, off, b, 0, BUNDLE);
                s.sendBytes(b);
            }
            s.finish();
            try (CancelHandle h = s.cancelHandle()) {
                h.cancel();
            }
            s.close();
            peer.assertKernelHeld(payload.length, "finish, cancel, close");
            peer.go();
            IOException end = peer.awaitEnd();
            assertTrue(end == null, "the peer's read ended with " + end);
            assertArrayEquals(payload, peer.received());
        }
    }
}
