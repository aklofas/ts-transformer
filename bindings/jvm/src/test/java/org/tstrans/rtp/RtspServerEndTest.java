package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.*;
import static org.junit.jupiter.api.Assumptions.assumeTrue;
import static org.tstrans.TestSupport.isLinux;
import static org.tstrans.TestSupport.rtspHeader;
import static org.tstrans.TestSupport.roundtripConfig;
import static org.tstrans.TestSupport.syntheticH264Idr;
import static org.tstrans.rtp.RtspTestSupport.startServer;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.TimeUnit;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.tstrans.RtspException;

/**
 * The three ways to end an {@link RtspServer} and what each leaves behind: {@link
 * RtspServer#close()} and {@link RtspServer#stop()} send a PLAY session the
 * {@code Notice: 5402} ANNOUNCE (a convention of deployed servers, in no RFC) before its connection
 * closes; the hard cancel ({@link
 * RtspServerCancelHandle#cancel()}) closes it with no Notice and refuses pushes, mount
 * registration and rule edits at once.
 *
 * <p>The reader is a plain {@link Socket} speaking RTSP by hand (OPTIONS, DESCRIBE,
 * SETUP over TCP-interleaved, PLAY): the library's RTSP client has no way to hand a
 * server-sent ANNOUNCE to the caller. Every read has a deadline. Linux-gated like the
 * other live RTSP server tests (real sockets + a tokio runtime), but for the reset at the write
 * timeout, whose rule differs from system to system.
 */
class RtspServerEndTest {

    /** Deadline for a connection to close and for a side thread to end. */
    private static final long END_MS = TimeUnit.SECONDS.toMillis(15);

    @Test
    @Timeout(40)
    void closeWithoutStopSendsTheNotice5402ToAPlayingSession() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live")) {
            // close() on a side thread, so this one reads the wire while close() runs.
            Thread closer = new Thread(server::close);
            closer.setDaemon(true);
            closer.start();
            Wire wire = player.readToEof(END_MS);
            closer.join(END_MS);
            assertFalse(closer.isAlive(), "close() did not return");
            assertTrue(wire.eof, () -> "close() left the connection open: " + wire.text);
            assertNotice(wire, player);
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(40)
    void stopSendsTheNotice5402ToAPlayingSession() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live")) {
            server.stop();
            server.close();
            Wire wire = player.readToEof(END_MS);
            assertTrue(wire.eof, () -> "stop() + close() left the connection open: " + wire.text);
            assertNotice(wire, player);
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(40)
    void hardCancelClosesAPlayingSessionWithoutANotice() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live");
             RtspServerCancelHandle cancel = server.cancelHandle()) {
            cancel.cancel();
            // No stop() and no close(): the cancel alone ends the session.
            Wire wire = player.readToEof(END_MS);
            assertTrue(wire.eof, () -> "the hard cancel left the connection open: " + wire.text);
            assertNoNotice(wire);
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(40)
    void stopAfterAHardCancelReturnsAndSendsNoNotice() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live");
             RtspServerCancelHandle cancel = server.cancelHandle()) {
            cancel.cancel();
            server.stop();
            Wire wire = player.readToEof(END_MS);
            assertTrue(wire.eof, () -> "the connection stayed open: " + wire.text);
            assertNoNotice(wire);
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(40)
    void closeAfterAHardCancelSendsNoNotice() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live");
             RtspServerCancelHandle cancel = server.cancelHandle()) {
            cancel.cancel();
            server.close();
            Wire wire = player.readToEof(END_MS);
            assertTrue(wire.eof, () -> "the connection stayed open: " + wire.text);
            assertNoNotice(wire);
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(30)
    void pushAfterAHardCancelThrowsClosed() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RtspServerCancelHandle cancel = server.cancelHandle()) {
            mount.pushVideo(syntheticH264Idr(), 0L, true);
            cancel.cancel();
            RtspException e = assertThrows(RtspException.class,
                () -> mount.pushVideo(syntheticH264Idr(), 3003L, true));
            assertEquals(RtspException.Kind.CLOSED, e.kind());
            // flush() is refused like the pushes; resetStats() still runs.
            RtspException f = assertThrows(RtspException.class, mount::flush);
            assertEquals(RtspException.Kind.CLOSED, f.kind());
            mount.resetStats();
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(30)
    void flushAfterStopOrCloseThrowsClosed() throws Exception {
        assumeLinux();
        for (boolean close : new boolean[] {false, true}) {
            RtspServer server = startServer();
            try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig())) {
                mount.pushVideo(syntheticH264Idr(), 0L, true);
                mount.flush();
                MountStats before = mount.stats();
                if (close) server.close(); else server.stop();
                RtspException e = assertThrows(RtspException.class, mount::flush,
                    close ? "after close()" : "after stop()");
                assertEquals(RtspException.Kind.CLOSED, e.kind());
                assertEquals(before, mount.stats());
            } finally {
                server.close();
            }
        }
    }

    /**
     * A {@link MountHandle} kept after {@link RtspServer#removeMount} is closed: its pushes
     * and {@code flush()} throw {@code CLOSED} while the server runs, and its getters still
     * answer.
     */
    @Test
    @Timeout(30)
    void aHandleKeptAfterRemoveMountIsClosed() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountHandle mount = server.addUnicastMount("/live", roundtripConfig())) {
            mount.pushVideo(syntheticH264Idr(), 0L, true);
            MountStats before = mount.stats();
            server.removeMount("/live");
            RtspException push = assertThrows(RtspException.class,
                () -> mount.pushVideo(syntheticH264Idr(), 3003L, true));
            assertEquals(RtspException.Kind.CLOSED, push.kind());
            RtspException flush = assertThrows(RtspException.class, mount::flush);
            assertEquals(RtspException.Kind.CLOSED, flush.kind());
            assertEquals(before, mount.stats());
            assertEquals("/live", mount.mountPath());
            assertEquals("unicast", mount.mountKind());
            assertTrue(mount.videoHandle().isPresent());
            assertEquals(0, server.stats().mounts());
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(30)
    void addUnicastMountAfterAHardCancelThrowsClosed() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (RtspServerCancelHandle cancel = server.cancelHandle()) {
            cancel.cancel();
            RtspException e = assertThrows(RtspException.class,
                () -> server.addUnicastMount("/late", roundtripConfig()));
            assertEquals(RtspException.Kind.CLOSED, e.kind());
        } finally {
            server.close();
        }
    }

    @Test
    @Timeout(30)
    void mountRulesEditAfterAHardCancelThrowsClosed() throws Exception {
        assumeLinux();
        RtspServer server = startServer();
        try (MountRules rules = server.mountRules();
             RtspServerCancelHandle cancel = server.cancelHandle()) {
            rules.set("/a", MountRule.both(MountPolicy.open()));
            cancel.cancel();
            RtspException e = assertThrows(RtspException.class,
                () -> rules.set("/b", MountRule.both(MountPolicy.open())));
            assertEquals(RtspException.Kind.CLOSED, e.kind());
            assertTrue(rules.isClosed());
            assertEquals(1, rules.size());
        } finally {
            server.close();
        }
    }

    /** Until {@code close()} the stopped server's counter goes on. */
    @Test
    @Timeout(60)
    void aStoppedServerCountsTheReaderItResetsAtTheUndeliveredTimeout() throws Exception {
        assumeLinux();
        // Longer than stop() takes with a reader that does not read.
        long timeoutMs = 3_000;
        // More than a receive buffer nobody reads from takes.
        byte[] nal = new byte[32 * 1024];
        java.util.Arrays.fill(nal, (byte) 0xBB);
        System.arraycopy(new byte[] {0, 0, 0, 1, 0x65}, 0, nal, 0, 5);
        try (RtspServer server = RtspServer.start(RtspServerConfig.builder()
                 .bindAddr("127.0.0.1:0")
                 .gracefulShutdownDrainMs(50)
                 .undeliveredTimeoutMs(timeoutMs)
                 .build());
             MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live")) {
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(20);
            while (server.stats().totalRtpBytesSent() < 1_000_000) {
                assertTrue(System.nanoTime() < deadline, "the media does not go out");
                mount.pushVideo(nal, 0, true);
                Thread.sleep(1);
            }
            // Before the end: a machine that stalls after it could show the reset.
            assertEquals(0, server.stats().connectionsResetUndelivered());
            long began = System.nanoTime();
            server.stop();
            // Before the default of 10 s, counted from the end, could pass.
            deadline = began + TimeUnit.SECONDS.toNanos(9);
            while (server.stats().connectionsResetUndelivered() == 0) {
                assertTrue(System.nanoTime() < deadline, "not reset");
                Thread.sleep(20);
            }
            long tookMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - began);
            assertTrue(tookMs >= timeoutMs, () -> "reset after " + tookMs + " ms");
            assertEquals(1, server.stats().connectionsResetUndelivered());
        }
    }

    /** A live connection whose reader has stopped reading; the stopped server still counts it. */
    @Test
    @Timeout(60)
    void aReaderThatStopsReadingIsResetAtTheWriteTimeout() throws Exception {
        long timeoutMs = 1_000;
        byte[] nal = new byte[32 * 1024];
        java.util.Arrays.fill(nal, (byte) 0xBB);
        System.arraycopy(new byte[] {0, 0, 0, 1, 0x65}, 0, nal, 0, 5);
        try (RtspServer server = RtspServer.start(RtspServerConfig.builder()
                 .bindAddr("127.0.0.1:0")
                 .gracefulShutdownDrainMs(50)
                 .writeTimeoutMs(timeoutMs)
                 .build());
             MountHandle mount = server.addUnicastMount("/live", roundtripConfig());
             RawPlayer player = new RawPlayer(port(server), "/live")) {
            long began = System.nanoTime();
            while (server.stats().writeTimeouts() == 0) {
                // On macOS what the reader has not acknowledged falls for about 5 s more, and
                // each fall starts the time again.
                assertTrue(System.nanoTime() - began < TimeUnit.SECONDS.toNanos(15), "not reset");
                mount.pushVideo(nal, 0, true);
                Thread.sleep(5);
            }
            long tookMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - began);
            assertTrue(tookMs >= timeoutMs, () -> "reset after " + tookMs + " ms");
            server.stop();
            ServerStats stats = server.stats();
            assertEquals(1, stats.writeTimeouts());
            assertEquals(0, stats.connectionsResetSendMemory());
            assertEquals(0, stats.connectionsResetUndelivered());
        }
    }

    /**
     * Each role's own side has the size set, which Linux doubles; the other side keeps what
     * every connection starts with. The sizes act on every system, but Java cannot ask the
     * server's socket, so {@code ss} does, which only Linux has.
     */
    @Test
    @Timeout(60)
    void theTwoBufferSizesReachTheConnectionsOfTheirRoles() throws Exception {
        assumeLinux();
        boolean ss = new java.io.File("/usr/bin/ss").canExecute();
        String ci = System.getenv("CI");
        // A CI machine without it would leave the two sizes' way through the native call unchecked.
        assertTrue(ss || ci == null || ci.isEmpty(), "needs ss (iproute2) on a CI machine");
        assumeTrue(ss, "needs ss (iproute2)");
        String start = Integer.toString(2 * 64 * 1024);
        try (RtspServer server = RtspServer.start(RtspServerConfig.builder()
                 .bindAddr("127.0.0.1:0")
                 .gracefulShutdownDrainMs(50)
                 .publisherRecvBuffer(96 * 1024)
                 .readerSendBuffer(160 * 1024)
                 .build());
             MountHandle live = server.addUnicastMount("/live", roundtripConfig());
             PublishMount pub = server.addPublishMount("/pub")) {
            int port = port(server);
            try (RtspPushSession push = RtspClient.push(
                    RtspClientConfig.of("rtsp://127.0.0.1:" + port + "/pub"),
                    PushDescription.mp2t())) {
                // The server's one connection.
                assertBuffers("sport = :" + port, Integer.toString(2 * 96 * 1024), start);
            }
            try (RawPlayer player = new RawPlayer(port, "/live")) {
                assertBuffers("sport = :" + port + " and dport = :" + player.sock.getLocalPort(),
                    start, Integer.toString(2 * 160 * 1024));
            }
        }
    }

    // ── helpers ──────────────────────────────────────────────────────────────

    /** The receive and the send buffer of the one established connection {@code filter} names. */
    private static void assertBuffers(String filter, String receive, String send)
        throws Exception {
        Process ss = new ProcessBuilder("/usr/bin/ss", "-tmnH", "state", "established", filter)
            .redirectErrorStream(true).start();
        String out = new String(ss.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
        assertEquals(0, ss.waitFor(), out);
        java.util.regex.Matcher m = java.util.regex.Pattern
            .compile("skmem:\\(r\\d+,rb(\\d+),t\\d+,tb(\\d+),").matcher(out);
        assertTrue(m.find(), () -> "no connection: " + out);
        assertEquals(receive + " " + send, m.group(1) + " " + m.group(2), out);
        assertFalse(m.find(), () -> "more than one connection: " + out);
    }

    private static void assumeLinux() {
        assumeTrue(isLinux(), "RTSP live server gated to Linux (real sockets + tokio runtime)");
    }

    private static int port(RtspServer server) {
        return server.localAddr().orElseThrow(() -> new AssertionError("server must be bound"))
            .getPort();
    }

    private static void assertNotice(Wire wire, RawPlayer player) {
        assertTrue(wire.text.contains("ANNOUNCE " + player.uri + " RTSP/1.0\r\n"),
            () -> "no ANNOUNCE before the connection closed: " + wire.text);
        assertTrue(wire.text.contains("Notice: 5402"),
            () -> "the ANNOUNCE carries no Notice 5402: " + wire.text);
        assertTrue(wire.text.contains("Session: " + player.session),
            () -> "the ANNOUNCE names another session: " + wire.text);
    }

    private static void assertNoNotice(Wire wire) {
        assertFalse(wire.text.contains("ANNOUNCE"),
            () -> "a Notice was sent: " + wire.text);
    }

    /** What a reader received after PLAY, and whether the server closed the connection. */
    private record Wire(String text, boolean eof) {}

    /**
     * A reader in PLAY on one unicast mount: OPTIONS, DESCRIBE, SETUP over
     * TCP-interleaved, PLAY. The server pushes nothing on it unless the mount is pushed.
     */
    private static final class RawPlayer implements AutoCloseable {
        private final Socket sock;
        private final InputStream in;
        private final OutputStream out;
        final String uri;
        final String session;
        private int cseq = 1;

        RawPlayer(int port, String path) throws IOException {
            sock = new Socket();
            sock.setTcpNoDelay(true);
            sock.setSoTimeout(5000);
            sock.connect(new InetSocketAddress("127.0.0.1", port), 5000);
            in = sock.getInputStream();
            out = sock.getOutputStream();
            uri = "rtsp://127.0.0.1:" + port + path;
            expect200(request("OPTIONS " + uri, "\r\n"));
            expect200(request("DESCRIBE " + uri, "Accept: application/sdp\r\n\r\n"));
            String setup = expect200(request("SETUP " + uri,
                "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"));
            session = rtspHeader(setup, "Session").split(";")[0].trim();
            expect200(request("PLAY " + uri, "Session: " + session + "\r\n\r\n"));
        }

        /** Read until the server closes the connection or {@code ms} pass. */
        Wire readToEof(long ms) throws IOException {
            sock.setSoTimeout(100);
            long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(ms);
            ByteArrayOutputStream acc = new ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            while (System.nanoTime() < deadline) {
                int n;
                try {
                    n = in.read(buf);
                } catch (SocketTimeoutException e) {
                    continue;
                } catch (IOException e) {
                    // A reset after the server's close: the connection is gone.
                    return new Wire(acc.toString(StandardCharsets.ISO_8859_1), true);
                }
                if (n < 0) return new Wire(acc.toString(StandardCharsets.ISO_8859_1), true);
                acc.write(buf, 0, n);
            }
            return new Wire(acc.toString(StandardCharsets.ISO_8859_1), false);
        }

        /** Send {@code start} + CSeq + {@code rest}; read the whole response, body included. */
        private String request(String start, String rest) throws IOException {
            String req = start + " RTSP/1.0\r\nCSeq: " + (cseq++) + "\r\n" + rest;
            out.write(req.getBytes(StandardCharsets.US_ASCII));
            out.flush();
            ByteArrayOutputStream head = new ByteArrayOutputStream();
            int matched = 0;
            byte[] end = {13, 10, 13, 10};
            while (matched < 4) {
                int b = in.read();
                if (b < 0) throw new IOException("server closed before answering " + start);
                head.write(b);
                matched = b == end[matched] ? matched + 1 : (b == 13 ? 1 : 0);
            }
            String resp = head.toString(StandardCharsets.US_ASCII);
            int length = 0;
            for (String line : resp.split("\r\n")) {
                if (line.toLowerCase(java.util.Locale.ROOT).startsWith("content-length:")) {
                    length = Integer.parseInt(line.substring(line.indexOf(':') + 1).trim());
                }
            }
            in.readNBytes(length);
            return resp;
        }

        private static String expect200(String resp) {
            assertTrue(resp.startsWith("RTSP/1.0 200"), () -> "refused: " + resp);
            return resp;
        }

        @Override public void close() throws IOException { sock.close(); }
    }
}
