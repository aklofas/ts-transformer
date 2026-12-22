package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;
import static org.junit.jupiter.api.Assumptions.assumeFalse;
import static org.junit.jupiter.api.Assumptions.assumeTrue;
import static org.tstrans.TestSupport.awaitInNative;
import static org.tstrans.TestSupport.isLinux;
import static org.tstrans.TestSupport.roundtripConfig;
import static org.tstrans.TestSupport.scaledMs;
import static org.tstrans.TestSupport.syntheticH264Idr;
import static org.tstrans.TestSupport.waitUntil;
import static org.tstrans.rtp.RtspTestSupport.nullBundle;
import static org.tstrans.rtp.RtspTestSupport.startServer;

import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.Base64;
import java.util.List;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.condition.EnabledIfSystemProperty;
import org.tstrans.MuxException;
import org.tstrans.RtpException;
import org.tstrans.RtspException;
import org.tstrans.internal.PushProbe;
import org.tstrans.mpegts.DemuxEvent;
import org.tstrans.mpegts.MuxerConfig;
import org.tstrans.mpegts.VideoCodec;
import org.tstrans.shells.CancelHandle;
import org.tstrans.shells.DemuxReceiver;
import org.tstrans.shells.EndReason;
import org.tstrans.shells.MuxSender;
import org.tstrans.shells.Sender;

/**
 * The publish direction of the RTSP client: {@link RtspClient#push}, {@link
 * PushDescription}, {@link RtspPushSession} and {@link RtspPushStats}.
 *
 * <p>Two kinds of server. The library's own {@link RtspServer} with a publish mount takes
 * the pushes whose media must arrive (Linux-gated like the other tests that start one:
 * real sockets and a tokio runtime). A scripted one-connection server written here
 * ({@link ScriptedRecordServer}) answers ANNOUNCE / SETUP / RECORD itself, so a test
 * chooses its TEARDOWN status or makes it stop reading. Every wait for a cross-thread
 * effect has a deadline.
 */
class RtspPushTest {

    /** An H.264 SPS and PPS a decoder takes (a 320x240 Baseline stream). */
    private static final byte[] SPS = Base64.getDecoder().decode("Z/QADJGWgUH7ARAAAAMAEAAAAwHg8UKq");
    private static final byte[] PPS = Base64.getDecoder().decode("aM4PGSA=");

    /** Seven MPEG-TS null packets: the largest payload {@code sendTs} takes. */
    private static final byte[] NULL_BUNDLE = nullBundle();

    /** A KLV unit: the start of a universal key and one byte. */
    private static final byte[] KLV = {0x06, 0x0E, 0x2B, 0x34, 0x01};

    // ── Media reaches the library's server ──────────────────────────────────

    @Test
    @Timeout(30)
    void mp2tPushThroughMuxSenderReachesTheMount() throws Exception {
        assumeLinux();
        try (RtspServer server = startServer();
             PublishMount mount = server.addPublishMount("/pub");
             DemuxReceiver rx = mount.intoDemuxReceiver()) {
            RtspPushSession push = RtspClient.push(serverConfig(server), PushDescription.mp2t());
            assertTrue(mount.publisher().isPresent(), "RECORD returned but the mount has no publisher");
            try (MuxSender tx = push.intoMuxSender(roundtripConfig())) {
                // The session moved into the sender.
                assertThrows(IllegalStateException.class, () -> push.sendTs(NULL_BUNDLE));
                for (int i = 0; i < 24; i++) tx.sendVideo(syntheticH264Idr(), i * 3003L, true);
                DemuxEvent.Video video = null;
                long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(scaledMs(5_000));
                while (video == null && System.nanoTime() < deadline) {
                    DemuxEvent ev = rx.recvEvent();
                    if (ev instanceof DemuxEvent.Video v) video = v;
                }
                assertNotNull(video, "no video reached the mount");
                tx.finish();
            }
            assertTrue(waitUntil(() -> mount.publisher().isEmpty(), scaledMs(5_000)), "the finished sender kept the mount");
        }
    }

    @Test
    @Timeout(30)
    void h264KlvPushReachesTheMountWithSenderReportAlignment() throws Exception {
        assumeLinux();
        final int units = 30;
        try (RtspServer server = startServer();
             PublishMount mount = server.addPublishMount("/pub");
             RtspPushSession push = RtspClient.push(serverConfig(server),
                 PushDescription.h264(List.of(SPS, PPS), true))) {
            for (int i = 0; i < units; i++) {
                long pts = i * 3003L;
                push.sendVideo(accessUnit(i), pts);
                push.sendKlv(new byte[] {0x06, 0x0E, 0x2B, 0x34, (byte) i}, pts);
            }
            // The mount holds the last access unit until the next one starts.
            assertTrue(waitUntil(() -> mount.stats().ausEmitted() >= units - 1
                    && mount.stats().klvUnitsEmitted() >= units - 1
                    && mount.stats().alignment() == ClockAlignment.SENDER_REPORT, scaledMs(5_000)),
                () -> "the mount stopped at " + mount.stats());
            assertEquals(0L, mount.stats().malformedPackets());
            assertEquals(PublishShape.ELEMENTARY, mount.publisher().orElseThrow().shape());
            assertTrue(mount.publisher().orElseThrow().klv());
        }
    }

    @Test
    @Timeout(30)
    void h264FromKeyFrameDescribesTheStream() throws Exception {
        assumeLinux();
        PushDescription d = PushDescription.h264FromKeyFrame(accessUnit(0), false);
        try (RtspServer server = startServer();
             PublishMount mount = server.addPublishMount("/pub");
             RtspPushSession push = RtspClient.push(serverConfig(server), d)) {
            for (int i = 0; i < 5; i++) push.sendVideo(accessUnit(i), i * 3003L);
            assertTrue(waitUntil(() -> mount.stats().ausEmitted() >= 4, scaledMs(5_000)),
                () -> "the mount stopped at " + mount.stats());
            assertFalse(mount.publisher().orElseThrow().klv());
        }
    }

    @Test
    void keyFramesWithoutParameterSetsAreIllegalArgument() {
        assertThrows(IllegalArgumentException.class,
            () -> PushDescription.h264FromKeyFrame(syntheticH264Idr(), false));
        assertThrows(IllegalArgumentException.class,
            () -> PushDescription.h265FromKeyFrame(syntheticH264Idr(), true));
        assertThrows(IllegalArgumentException.class,
            () -> PushDescription.h264FromKeyFrame(new byte[0], false));
    }

    @Test
    @Timeout(30)
    void tryWithResourcesDrainsAndCloses() throws Exception {
        assumeLinux();
        final int bundles = 400;
        try (RtspServer server = startServer();
             PublishMount mount = server.addPublishMount("/pub")) {
            try (RtspPushSession push = RtspClient.push(serverConfig(server), PushDescription.mp2t())) {
                for (int i = 0; i < bundles; i++) push.sendTs(NULL_BUNDLE);
            }
            // close() wrote every queued packet before its TEARDOWN.
            assertTrue(waitUntil(() -> mount.stats().rtpPacketsReceived() == bundles, scaledMs(5_000)),
                () -> "the mount counted " + mount.stats().rtpPacketsReceived() + " of " + bundles);
            assertTrue(waitUntil(() -> mount.publisher().isEmpty(), scaledMs(5_000)), "the closed push kept the mount");
        }
    }

    @Test
    @Timeout(30)
    void aTeardownWithAStatsReaderRunningEndsCleanly() throws Exception {
        assumeLinux();
        final int bundles = 50;
        try (RtspServer server = startServer();
             PublishMount mount = server.addPublishMount("/pub")) {
            // Nothing here shows the TEARDOWN met the reader inside stats(): the hooks-only
            // probe tests below pin that case. This one checks the outcome with a real
            // reader looping on another thread, over several rounds.
            for (int round = 0; round < 10; round++) {
                long before = mount.stats().rtpPacketsReceived();
                RtspPushSession push = RtspClient.push(serverConfig(server), PushDescription.mp2t());
                AtomicReference<Throwable> readerError = new AtomicReference<>();
                AtomicLong reads = new AtomicLong();
                AtomicBoolean stop = new AtomicBoolean();
                // stats() never takes the session; isSessionAlive() peeks at it, so the
                // TEARDOWN can still meet a session held for a moment.
                Thread reader = new Thread(() -> {
                    try {
                        while (!stop.get()) {
                            push.stats();
                            push.isSessionAlive();
                            reads.incrementAndGet();
                        }
                    } catch (Throwable t) {
                        readerError.set(t);
                    }
                }, "stats-reader");
                reader.setDaemon(true);
                reader.start();
                for (int i = 0; i < bundles; i++) push.sendTs(NULL_BUNDLE);
                assertTrue(waitUntil(() -> reads.get() > 0, scaledMs(5_000)), "the reader never read");
                // A reader holding the session for a moment is not a call to cancel: the
                // TEARDOWN is accepted, so nothing is thrown.
                push.teardown();
                stop.set(true);
                reader.join(scaledMs(5_000));
                assertFalse(reader.isAlive(), "the stats reader did not end");
                assertEquals(null, readerError.get());
                final int r = round;
                assertTrue(waitUntil(() -> mount.stats().rtpPacketsReceived() - before == bundles, scaledMs(5_000)),
                    () -> "round " + r + ": the mount counted "
                        + (mount.stats().rtpPacketsReceived() - before) + " of " + bundles);
                assertTrue(waitUntil(() -> mount.publisher().isEmpty(), scaledMs(5_000)), "the torn-down push kept the mount");
            }
        }
    }

    @Test
    @Timeout(30)
    void h265PushIsRefused415ByTheLibraryServer() throws Exception {
        assumeLinux();
        try (RtspServer server = startServer();
             PublishMount mount = server.addPublishMount("/pub")) {
            PushDescription d = PushDescription.h265(
                new byte[] {0x40, 0x01, 0x0C}, new byte[] {0x42, 0x01, 0x01}, new byte[] {0x44, 0x01, (byte) 0xC1},
                false);
            RtspException e = assertThrows(RtspException.class,
                () -> RtspClient.push(serverConfig(server), d));
            assertEquals(RtspException.Kind.PROTOCOL, e.kind());
            assertTrue(e.getMessage().contains("415"), e.getMessage());
            assertTrue(mount.publisher().isEmpty());
        }
    }

    // ── Errors and the session's lifecycle, against the scripted server ─────

    @Test
    @Timeout(30)
    void teardownReportsARefusedTeardown() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(501, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            RtspException e = assertThrows(RtspException.class, push::teardown);
            assertEquals(RtspException.Kind.PROTOCOL, e.kind());
            assertTrue(e.getMessage().contains("501"), e.getMessage());
            assertTrue(peer.awaitMethod("TEARDOWN"));
            // The media went out before the TEARDOWN.
            assertEquals(1L, peer.rtpFramesRead.get(), "the RTP frame before the TEARDOWN");
            // teardown() closed the session.
            assertThrows(IllegalStateException.class, () -> push.sendTs(NULL_BUNDLE));
            push.close();
        }
    }

    @Test
    @Timeout(30)
    void closeIsSilentAboutARefusedTeardown() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(501, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            // The situation in which teardown() throws PROTOCOL: close() reports nothing.
            push.close();
            assertTrue(peer.awaitMethod("TEARDOWN"));
            assertEquals(1L, peer.rtpFramesRead.get(), "the RTP frame before the TEARDOWN");
            assertThrows(IllegalStateException.class, () -> push.sendTs(NULL_BUNDLE));
        }
    }

    @Test
    @Timeout(30)
    void aPushHonoursTheInterval() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspClientConfig cfg = RtspClientConfig.builder(peer.url())
                .keepaliveIntervalMs(200).userAgent("example-agent/1").build();
            try (RtspPushSession push = RtspClient.push(cfg, PushDescription.mp2t())) {
                // The SETUP reply says timeout=60: without the interval the first ping
                // would come after 30 s.
                assertTrue(waitUntil(() -> pingsAfterRecord(peer.methods) >= 2, scaledMs(5_000)),
                    () -> "no pings after RECORD: " + peer.methods);
                assertTrue(push.isSessionAlive());
            }
        }
    }

    /** OPTIONS or GET_PARAMETER requests read after the RECORD. */
    private static long pingsAfterRecord(List<String> methods) {
        List<String> m = List.copyOf(methods);
        int record = m.indexOf("RECORD");
        if (record < 0) return 0;
        return m.subList(record + 1, m.size()).stream()
            .filter(x -> x.equals("OPTIONS") || x.equals("GET_PARAMETER")).count();
    }

    @Test
    @Timeout(30)
    void teardownAcceptedReturnsAndClosesTheSession() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            assertEquals(ScriptedRecordServer.SESSION, push.sessionId());
            assertTrue(push.isSessionAlive());
            push.teardown();
            assertThrows(IllegalStateException.class, push::teardown);
            push.close();
            assertEquals(List.of("ANNOUNCE", "SETUP", "RECORD", "TEARDOWN"), peer.methods);
        }
    }

    @Test
    @Timeout(30)
    void cancelFromASecondThreadReleasesAParkedSendAsClosed() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true);
             RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            Sending sending = Sending.start(push);
            sending.awaitParked();
            // The handle answers while the send holds the session.
            long asked = System.nanoTime();
            try (RtspCancelHandle cancel = push.cancelHandle()) {
                long handleMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - asked);
                assertTrue(handleMs < scaledMs(500), "cancelHandle() waited " + handleMs + " ms");
                assertTrue(sending.thread.isAlive(), "the send ended before the cancel");
                long t0 = System.nanoTime();
                cancel.cancel();
                assertTrue(sending.join(scaledMs(1_000)), "the parked send outlived the cancel by 1 s");
                long tookMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
                assertTrue(tookMs <= scaledMs(1_000), "the cancel took " + tookMs + " ms");
                RtpException e = assertInstanceOf(RtpException.class, sending.error.get());
                assertEquals(RtpException.Kind.CLOSED, e.kind());
                assertTrue(cancel.isCancelled());
            }
            RtpException again = assertThrows(RtpException.class, () -> push.sendTs(NULL_BUNDLE));
            assertEquals(RtpException.Kind.CLOSED, again.kind());
        }
    }

    @Test
    @Timeout(30)
    void closeDuringAParkedSendCancelsFirst() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            Sending sending = Sending.start(push);
            sending.awaitParked();
            long t0 = System.nanoTime();
            push.close();
            long tookMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
            // The cancel releases the send at once; the TEARDOWN is bounded at
            // 500 ms and the client's thread at 2 s.
            assertTrue(tookMs < scaledMs(4_000), "close() took " + tookMs + " ms");
            assertTrue(sending.join(scaledMs(1_000)), "the parked send did not end");
            RtpException e = assertInstanceOf(RtpException.class, sending.error.get());
            assertEquals(RtpException.Kind.CLOSED, e.kind());
        }
    }

    @Test
    @Timeout(30)
    void closeDuringAPauseAwaitingItsReplyCancelsFirst() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            AtomicReference<Throwable> pauseError = new AtomicReference<>();
            Thread pausing = new Thread(() -> {
                try {
                    push.pause();
                } catch (Throwable t) {
                    pauseError.set(t);
                }
            }, "pausing");
            pausing.setDaemon(true);
            pausing.start();
            // The PAUSE is on the wire and its reply never comes: the call waits up to
            // its 10 s request timeout unless the close cancels it.
            assertTrue(peer.awaitMethod("PAUSE"), "the PAUSE was never written");
            long t0 = System.nanoTime();
            push.close();
            long tookMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
            assertTrue(tookMs < scaledMs(4_000), "close() took " + tookMs + " ms");
            pausing.join(scaledMs(1_000));
            assertFalse(pausing.isAlive(), "the pause did not end");
            RtspException e = assertInstanceOf(RtspException.class, pauseError.get());
            assertEquals(RtspException.Kind.CLOSED, e.kind());
        }
    }

    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aTeardownWaitsForAQueryCallWithoutCancelling() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                for (int i = 0; i < 5; i++) push.sendTs(NULL_BUNDLE);
                Side holder = Side.start("query-holder", () -> PushProbe.nHoldAsReader(push.nativeHandleForTest()));
                try {
                    assertTrue(waitUntil(PushProbe::nReaderHolds, scaledMs(5_000)), "the probe never held the session");
                    long rounds = PushProbe.nWaitRounds();
                    Side tearing = Side.start("tearing-down", push::teardown);
                    // The teardown has met the session held by the query; only then does
                    // the query let go.
                    awaitWaitRound(tearing, rounds);
                    PushProbe.nRelease();
                    // A query holding the session is not a call to cancel: the TEARDOWN is
                    // accepted (a cancelled session's teardown() throws CLOSED).
                    tearing.assertEndedNormally();
                } finally {
                    PushProbe.nRelease();
                }
                holder.assertEndedNormally();
                assertTrue(peer.awaitMethod("TEARDOWN"));
                assertEquals(5L, peer.rtpFramesRead.get(), "the queued media was not all written");
            } finally {
                push.close();
            }
        }
    }

    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aTeardownBehindAQueryDoesNotCancelForASendWaitingForTheSession() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                for (int i = 0; i < 3; i++) push.sendTs(NULL_BUNDLE);
                Side holder = Side.start("query-holder", () -> PushProbe.nHoldAsReader(push.nativeHandleForTest()));
                try {
                    assertTrue(waitUntil(PushProbe::nReaderHolds, scaledMs(5_000)), "the probe never held the session");
                    // A send that waits for the session behind the query: it does not hold it.
                    Side sender = Side.start("waiting-sender", () -> push.sendTs(NULL_BUNDLE));
                    awaitInNative(sender.thread, "nSendTs", scaledMs(5_000));
                    long rounds = PushProbe.nWaitRounds();
                    Side tearing = Side.start("tearing-down", push::teardown);
                    awaitWaitRound(tearing, rounds);
                    PushProbe.nRelease();
                    // Neither holder can park on the network, so nothing is cancelled: the
                    // TEARDOWN is accepted, and the waiting send runs nothing.
                    tearing.assertEndedNormally();
                    RtpException e = assertInstanceOf(RtpException.class, sender.endedWith());
                    assertEquals(RtpException.Kind.CLOSED, e.kind());
                } finally {
                    PushProbe.nRelease();
                }
                holder.assertEndedNormally();
                assertTrue(peer.awaitMethod("TEARDOWN"));
                assertEquals(3L, peer.rtpFramesRead.get(), "the waiting send wrote a frame");
            } finally {
                push.close();
            }
        }
    }

    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aBlockingCallThatGetsTheSessionAfterACloseBeganRunsNothing() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                push.sendTs(NULL_BUNDLE);
                assertTrue(waitUntil(() -> peer.rtpFramesRead.get() == 1, scaledMs(5_000)), "RTP frames read: " + peer.rtpFramesRead.get());
                // The flag a close sets before it takes the session; the session is free.
                PushProbe.nMarkClosing(push.nativeHandleForTest());
                RtpException send = assertThrows(RtpException.class, () -> push.sendTs(NULL_BUNDLE));
                assertEquals(RtpException.Kind.CLOSED, send.kind());
                RtspException pause = assertThrows(RtspException.class, push::pause);
                assertEquals(RtspException.Kind.CLOSED, pause.kind());
                RtspException resume = assertThrows(RtspException.class, push::resume);
                assertEquals(RtspException.Kind.CLOSED, resume.kind());
                // A query still answers.
                assertEquals(1L, push.stats().packetsSent());
            } finally {
                push.close();
            }
            assertTrue(peer.awaitMethod("TEARDOWN"));
            assertEquals(1L, peer.rtpFramesRead.get(), "a call after the close began sent a frame");
            assertFalse(peer.methods.contains("PAUSE"), "a PAUSE was written: " + peer.methods);
            assertEquals(1L, peer.methods.stream().filter("RECORD"::equals).count(), "a RECORD was written again");
        }
    }

    @Test
    @Timeout(30)
    void callsAfterCloseThrowIllegalState() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.close();
            push.close();
            assertThrows(IllegalStateException.class, () -> push.sendTs(NULL_BUNDLE));
            assertThrows(IllegalStateException.class, () -> push.sendVideo(syntheticH264Idr(), 0L));
            assertThrows(IllegalStateException.class, () -> push.sendKlv(KLV, 0L));
            assertThrows(IllegalStateException.class, push::pause);
            assertThrows(IllegalStateException.class, push::resume);
            assertThrows(IllegalStateException.class, push::teardown);
            assertThrows(IllegalStateException.class, push::cancelHandle);
            // The counters and the end answer after close.
            assertEquals(0L, push.stats().packetsSent());
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            assertEquals(Optional.empty(), push.endDetail());
            assertThrows(IllegalStateException.class, push::sessionId);
            assertFalse(push.isSessionAlive());
            assertThrows(IllegalStateException.class, push::intoSender);
            assertThrows(IllegalStateException.class, () -> push.intoMuxSender(roundtripConfig()));
            assertTrue(peer.awaitMethod("TEARDOWN"));
        }
    }

    @Test
    @Timeout(30)
    void isSessionAliveNeverWaitsAndIsFalseOnceClosedOrConverted() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                Sending sending = Sending.start(push);
                sending.awaitParked();
                // A send parked on the server holds the session: the probe answers at
                // once, and a call in flight counts as live.
                AtomicReference<Boolean> alive = new AtomicReference<>();
                Side probing = Side.start("probing", () -> alive.set(push.isSessionAlive()));
                probing.thread.join(scaledMs(1_000));
                assertFalse(probing.thread.isAlive(), "isSessionAlive() waited for the parked send");
                assertEquals(Boolean.TRUE, alive.get());
                push.close();
                assertTrue(sending.join(scaledMs(1_000)), "the parked send did not end");
                assertFalse(push.isSessionAlive());
            } finally {
                push.close();
            }
        }
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (Sender tx = push.intoSender()) {
                assertFalse(push.isSessionAlive());
            }
        }
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.teardown();
            assertFalse(push.isSessionAlive());
        }
    }

    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aConversionWaitsForAQueryCallAndThenConverts() throws Exception {
        for (boolean mux : new boolean[] {false, true}) {
            try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
                RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
                AtomicReference<AutoCloseable> shell = new AtomicReference<>();
                try {
                    Side holder = Side.start("query-holder", () -> PushProbe.nHoldAsReader(push.nativeHandleForTest()));
                    try {
                        assertTrue(waitUntil(PushProbe::nReaderHolds, scaledMs(5_000)), "the probe never held the session");
                        long rounds = PushProbe.nWaitRounds();
                        Side converting = Side.start("converting", () -> shell.set(
                            mux ? push.intoMuxSender(roundtripConfig()) : push.intoSender()));
                        // The conversion has met the session held by the query; only then
                        // does the query let go.
                        awaitWaitRound(converting, rounds);
                        PushProbe.nRelease();
                        // A query holding the session is not a reason to refuse.
                        converting.assertEndedNormally();
                    } finally {
                        PushProbe.nRelease();
                    }
                    holder.assertEndedNormally();
                    assertNotNull(shell.get(), "no shell came back");
                    // The session moved into the shell.
                    assertThrows(IllegalStateException.class, () -> push.sendTs(NULL_BUNDLE));
                    assertFalse(push.isSessionAlive());
                } finally {
                    AutoCloseable tx = shell.get();
                    if (tx != null) tx.close();
                    push.close();
                }
                assertTrue(peer.awaitMethod("TEARDOWN"), "the shell's close wrote no TEARDOWN: " + peer.methods);
            }
        }
    }

    @Test
    @Timeout(30)
    void aConversionWhileASendIsParkedIsRefusedAndConsumesNothing() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                Sending sending = Sending.start(push);
                sending.awaitParked();
                // A send parked on the server holds the session: each conversion refuses
                // at once instead of waiting for it.
                for (Call convert : List.<Call>of(push::intoSender, () -> push.intoMuxSender(roundtripConfig()))) {
                    Side converting = Side.start("converting", convert);
                    converting.thread.join(scaledMs(1_000));
                    assertFalse(converting.thread.isAlive(), "the conversion waited for the parked send");
                    IllegalStateException e = assertInstanceOf(IllegalStateException.class, converting.error.get());
                    assertTrue(e.getMessage().contains("in progress"), e.getMessage());
                }
                // Nothing was consumed: the session still answers, and its close cancels
                // the parked send.
                assertTrue(push.isSessionAlive());
                push.cancelHandle().close();
                push.close();
                assertTrue(sending.join(scaledMs(1_000)), "the parked send did not end");
                RtpException e = assertInstanceOf(RtpException.class, sending.error.get());
                assertEquals(RtpException.Kind.CLOSED, e.kind());
            } finally {
                push.close();
            }
        }
    }

    @Test
    @Timeout(30)
    void aRefusedConversionLeavesTheSessionUsableOnceTheParkedSendHasEnded() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                Sending sending = Sending.start(push);
                sending.awaitParked();
                Side converting = Side.start("converting", push::intoSender);
                converting.thread.join(scaledMs(1_000));
                assertFalse(converting.thread.isAlive(), "the conversion waited for the parked send");
                assertInstanceOf(IllegalStateException.class, converting.error.get());
                // The server reads again: the parked send returns, and the sends after it
                // and a pause do their work on the same session.
                long parkedAt = sending.sent.get();
                peer.resumeReading();
                assertTrue(waitUntil(() -> sending.sent.get() > parkedAt + 10 || !sending.thread.isAlive(), scaledMs(5_000)),
                    "the sends did not go on");
                assertTrue(sending.thread.isAlive(), "a send after the refusal threw: " + sending.error.get());
                push.pause();
                assertTrue(peer.awaitMethod("PAUSE"));
                // The close then ends the session and the sending thread.
                push.close();
                assertTrue(sending.join(scaledMs(5_000)), "the sending thread did not end");
                Throwable t = sending.error.get();
                assertTrue(t instanceof IllegalStateException
                        || (t instanceof RtpException r && r.kind() == RtpException.Kind.CLOSED),
                    "the send after the close: " + t);
                assertTrue(peer.awaitMethod("TEARDOWN"));
            } finally {
                push.close();
            }
        }
    }

    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aConversionAndTheLivenessProbeThatMeetABegunCloseReportItClosed() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try {
                Side holder = Side.start("query-holder", () -> PushProbe.nHoldAsReader(push.nativeHandleForTest()));
                try {
                    assertTrue(waitUntil(PushProbe::nReaderHolds, scaledMs(5_000)), "the probe never held the session");
                    // A call holds the session: live.
                    assertTrue(push.isSessionAlive());
                    // The flag a close sets before it waits for the session.
                    PushProbe.nMarkClosing(push.nativeHandleForTest());
                    assertFalse(push.isSessionAlive(), "a session whose close has begun read live");
                    // Each conversion reports the session closed at once, without waiting
                    // for the call that holds it.
                    for (Call convert : List.<Call>of(push::intoSender, () -> push.intoMuxSender(roundtripConfig()))) {
                        Side converting = Side.start("converting", convert);
                        converting.thread.join(scaledMs(1_000));
                        assertFalse(converting.thread.isAlive(), "the conversion waited for the held session");
                        IllegalStateException e = assertInstanceOf(IllegalStateException.class, converting.error.get());
                        assertTrue(e.getMessage().contains("closed"), e.getMessage());
                    }
                } finally {
                    PushProbe.nRelease();
                }
                holder.assertEndedNormally();
            } finally {
                push.close();
            }
        }
    }

    @Test
    @Timeout(30)
    void pauseAndResume() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            push.sendTs(NULL_BUNDLE);
            push.pause();
            RtspException twice = assertThrows(RtspException.class, push::pause);
            assertEquals(RtspException.Kind.PROTOCOL, twice.kind());
            push.resume();
            push.sendTs(NULL_BUNDLE);
            assertTrue(peer.awaitMethod("RECORD", 2));
            assertTrue(peer.methods.contains("PAUSE"));
        }
    }

    @Test
    @Timeout(30)
    void intoMuxSenderOnAnElementaryPushIsIllegalArgumentAndKeepsTheSession() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession push = RtspClient.push(peer.config(),
                 PushDescription.h264(List.of(SPS, PPS), false))) {
            assertThrows(IllegalArgumentException.class, () -> push.intoMuxSender(roundtripConfig()));
            assertThrows(IllegalArgumentException.class, push::intoSender);
            push.sendVideo(accessUnit(0), 0L);
            assertTrue(push.isSessionAlive());
            assertEquals(ScriptedRecordServer.SESSION, push.sessionId());
        }
    }

    @Test
    @Timeout(30)
    void aRefusedProgramConfigKeepsTheSession() throws Exception {
        MuxerConfig refused = MuxerConfig.builder()
            .programNumber(1).pmtPid(0x1000)
            .addVideo(0x1000, VideoCodec.H264)
            .build();
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            MuxException e = assertThrows(MuxException.class, () -> push.intoMuxSender(refused));
            assertEquals(MuxException.Kind.CONFIG_INVALID, e.kind());
            push.sendTs(NULL_BUNDLE);
            assertTrue(waitUntil(() -> peer.rtpFramesRead.get() == 1, scaledMs(5_000)), "RTP frames read: " + peer.rtpFramesRead.get());
            try (Sender tx = push.intoSender()) {
                assertThrows(IllegalStateException.class, () -> push.sendTs(NULL_BUNDLE));
                tx.sendBytes(NULL_BUNDLE);
                // Read before the close: a sender's close() cancels the session first
                // and drops media still queued.
                assertTrue(waitUntil(() -> peer.rtpFramesRead.get() == 2, scaledMs(5_000)), "RTP frames read: " + peer.rtpFramesRead.get());
            }
            assertTrue(peer.awaitMethod("TEARDOWN"));
        }
    }

    @Test
    @Timeout(30)
    void wrongTrackAndEmptyUnitsAreIllegalArgument() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession h264 = RtspClient.push(peer.config(),
                 PushDescription.h264(List.of(SPS, PPS), false))) {
            assertThrows(IllegalArgumentException.class, () -> h264.sendKlv(KLV, 0L));
            assertThrows(IllegalArgumentException.class, () -> h264.sendTs(NULL_BUNDLE));
            assertThrows(IllegalArgumentException.class, () -> h264.sendVideo(new byte[0], 0L));
            assertThrows(IllegalArgumentException.class, () -> h264.sendVideo(new byte[] {0, 0, 0, 1}, 0L));
            h264.sendVideo(accessUnit(0), 0L);
            assertEquals(0L, h264.stats().framesDroppedInbound());
        }
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession klv = RtspClient.push(peer.config(),
                 PushDescription.h264(List.of(SPS, PPS), true))) {
            assertThrows(IllegalArgumentException.class, () -> klv.sendKlv(new byte[0], 0L));
            klv.sendKlv(KLV, 0L);
        }
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession mp2t = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            assertThrows(IllegalArgumentException.class, () -> mp2t.sendVideo(accessUnit(0), 0L));
            assertThrows(IllegalArgumentException.class, () -> mp2t.sendKlv(KLV, 0L));
            RtpException tooLarge = assertThrows(RtpException.class,
                () -> mp2t.sendTs(new byte[NULL_BUNDLE.length + 188]));
            assertEquals(RtpException.Kind.TOO_LARGE, tooLarge.kind());
            RtpException notTs = assertThrows(RtpException.class, () -> mp2t.sendTs(new byte[188]));
            assertEquals(RtpException.Kind.BROKEN, notTs.kind());
            // Neither refusal ended the session.
            mp2t.sendTs(NULL_BUNDLE);
        }
    }

    @Test
    @Timeout(30)
    void transportUdpIsUnsupportedTransport() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspClientConfig udp = RtspClientConfig.builder(peer.url())
                .transportPref(TransportPref.UDP).keepalive(false).build();
            RtspException e = assertThrows(RtspException.class,
                () -> RtspClient.push(udp, PushDescription.mp2t()));
            assertEquals(RtspException.Kind.UNSUPPORTED_TRANSPORT, e.kind());
            assertFalse(peer.methods.contains("SETUP"), "a SETUP was written: " + peer.methods);
        }
    }

    @Test
    @Timeout(30)
    void rtspVersion2IsRefusedLocally() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspClientConfig v2 = RtspClientConfig.builder(peer.url())
                .rtspVersion(RtspVersion.V2_0).keepalive(false).build();
            RtspException e = assertThrows(RtspException.class,
                () -> RtspClient.push(v2, PushDescription.mp2t()));
            assertEquals(RtspException.Kind.PROTOCOL, e.kind());
            assertFalse(peer.methods.contains("ANNOUNCE"), "an ANNOUNCE was written: " + peer.methods);
        }
    }

    @Test
    @Timeout(30)
    void anH264DescriptionWithoutParameterSetsIsRefusedAsProtocol() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspException e = assertThrows(RtspException.class,
                () -> RtspClient.push(peer.config(), PushDescription.h264(List.of(), false)));
            assertEquals(RtspException.Kind.PROTOCOL, e.kind());
            assertFalse(peer.methods.contains("ANNOUNCE"), "an ANNOUNCE was written: " + peer.methods);
        }
    }

    @Test
    @Timeout(30)
    void statsCountsPacketsAndReports() throws Exception {
        final int bundles = 10;
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
             RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            RtspPushStats before = push.stats();
            assertEquals(0L, before.packetsSent());
            assertEquals(0L, before.senderReportsSent());
            for (int i = 0; i < bundles; i++) push.sendTs(NULL_BUNDLE);
            RtspPushStats s = push.stats();
            assertEquals(bundles, s.packetsSent());
            assertEquals(bundles * (12L + NULL_BUNDLE.length), s.bytesSent());
            assertTrue(s.senderReportsSent() >= 1, s.toString());
            // The scripted server sends no receiver report.
            assertEquals(0L, s.receiverReports());
            assertEquals(0, s.fractionLostQ8());
            assertEquals(0L, s.cumulativeLost());
            assertEquals(0L, s.framesDroppedInbound());
            assertEquals(0L, s.framesDroppedAtClose());
        }
    }

    @Test
    void descriptionsCopyTheirArguments() {
        byte[] sps = SPS.clone();
        PushDescription d = PushDescription.h264(List.of(sps, PPS), true);
        sps[0] = 0;
        assertArrayEquals(SPS, d.parameterSets()[0]);
        assertEquals(PushDescription.KIND_H264, d.kind());
        assertTrue(d.klv());
        assertThrows(NullPointerException.class, () -> PushDescription.h264(null, false));
        assertThrows(NullPointerException.class, () -> PushDescription.h264(List.of(SPS, null), false));
        assertThrows(NullPointerException.class, () -> PushDescription.h265(null, SPS, PPS, false));
        assertThrows(NullPointerException.class, () -> PushDescription.h264FromKeyFrame(null, false));
    }

    @Test
    @Timeout(30)
    void statsAnswersAtOnceWhileASendIsParked() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true);
             RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            Sending sending = Sending.start(push);
            sending.awaitParked();
            awaitInNative(sending.thread, "nSendTs", scaledMs(5_000));
            AtomicReference<RtspPushStats> got = new AtomicReference<>();
            AtomicReference<Optional<EndReason>> reason = new AtomicReference<>();
            Side reading = Side.start("reading", () -> {
                got.set(push.stats());
                reason.set(push.endReason());
            });
            reading.thread.join(scaledMs(2_500));
            assertFalse(reading.thread.isAlive(), "stats() waited for the parked send");
            reading.assertEndedNormally();
            assertTrue(got.get().packetsSent() >= sending.sent.get(), got.get().toString());
            assertEquals(Optional.empty(), reason.get());
            assertTrue(sending.thread.isAlive(), "the send ended before the answer");
            try (RtspCancelHandle h = push.cancelHandle()) {
                h.cancel();
            }
            assertTrue(sending.join(scaledMs(5_000)), "the parked send did not end");
        }
    }

    @Test
    @Timeout(30)
    void endReasonAfterAServerClose() throws Exception {
        ScriptedRecordServer peer = new ScriptedRecordServer(200, false);
        try (RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            push.sendTs(NULL_BUNDLE);
            assertTrue(waitUntil(() -> peer.rtpFramesRead.get() == 1, scaledMs(5_000)));
            assertEquals(Optional.empty(), push.endReason());
            peer.close();
            assertTrue(waitUntil(() -> push.endReason().isPresent(), scaledMs(5_000)), "no end reason after the server closed");
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            assertEquals(1L, push.stats().packetsSent());
        }
    }

    @Test
    @Timeout(30)
    void statsAndEndReasonAfterClose() throws Exception {
        final int bundles = 10;
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            for (int i = 0; i < bundles; i++) push.sendTs(NULL_BUNDLE);
            RtspPushStats before = push.stats();
            push.close();
            assertTrue(peer.awaitMethod("TEARDOWN"));
            RtspPushStats after = push.stats();
            assertEquals(bundles, after.packetsSent());
            assertEquals(peer.rtpFramesRead.get(), after.packetsSent());
            assertEquals(0L, after.framesDroppedAtClose());
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            // A record taken before the close keeps its values.
            assertEquals(bundles, before.packetsSent());
        }
        // A teardown the server accepted, the same way.
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            for (int i = 0; i < 5; i++) push.sendTs(NULL_BUNDLE);
            push.teardown();
            assertEquals(5L, push.stats().packetsSent());
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            push.close();
            assertEquals(5L, push.stats().packetsSent());
        }
    }

    @Test
    @Timeout(30)
    void statsAndEndReasonAfterIntoSender() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (Sender tx = push.intoSender()) {
                for (int i = 0; i < 3; i++) tx.sendBytes(NULL_BUNDLE);
                tx.flush();
                // The counters follow the push the sender owns.
                assertTrue(waitUntil(() -> push.stats().packetsSent() == 3, scaledMs(5_000)), () -> push.stats().toString());
                assertEquals(Optional.empty(), push.endReason());
            }
            // The sender's close cancels first.
            assertEquals(Optional.of(EndReason.CANCELLED), push.endReason());
            push.close();
            assertEquals(3L, push.stats().packetsSent());
            assertEquals(Optional.of(EndReason.CANCELLED), push.endReason());
        }
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (MuxSender tx = push.intoMuxSender(roundtripConfig())) {
                for (int i = 0; i < 20; i++) tx.sendVideo(syntheticH264Idr(), i * 3000L, true);
                assertTrue(waitUntil(() -> push.stats().packetsSent() > 0
                        && push.stats().packetsSent() == peer.rtpFramesRead.get(), scaledMs(5_000)),
                    () -> push.stats() + " against " + peer.rtpFramesRead.get() + " read");
                assertEquals(Optional.empty(), push.endReason());
            }
            assertEquals(Optional.of(EndReason.CANCELLED), push.endReason());
            push.close();
        }
    }

    @Test
    @Timeout(60)
    void statsRacingCloseNeverFails() throws Exception {
        for (int round = 0; round < 10; round++) {
            try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
                RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
                push.sendTs(NULL_BUNDLE);
                AtomicBoolean stop = new AtomicBoolean();
                AtomicLong reads = new AtomicLong();
                Side reader = Side.start("racing-reader", () -> {
                    while (!stop.get()) {
                        assertNotNull(push.stats());
                        assertNotNull(push.endReason());
                        assertNotNull(push.endDetail());
                        reads.incrementAndGet();
                    }
                });
                assertTrue(waitUntil(() -> reads.get() > 0, scaledMs(5_000)));
                push.close();
                long n = reads.get();
                assertTrue(waitUntil(() -> reads.get() > n + 10, scaledMs(5_000)), "the reader stopped after the close");
                stop.set(true);
                reader.assertEndedNormally();
                assertEquals(1L, push.stats().packetsSent());
            }
        }
    }

    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aPoisonedPushRefusesCallsButCloses() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            PushProbe.nPoison(push.nativeHandleForTest());
            for (Call call : List.<Call>of(() -> push.sendTs(NULL_BUNDLE),
                    () -> push.sendVideo(syntheticH264Idr(), 0L), () -> push.sendKlv(KLV, 0L),
                    push::pause, push::resume, push::intoSender,
                    () -> push.intoMuxSender(roundtripConfig()))) {
                RtspException e = assertThrows(RtspException.class, call::run);
                assertEquals(RtspException.Kind.CLOSED, e.kind());
                assertTrue(e.getMessage().contains("poisoned"), e.getMessage());
            }
            assertFalse(push.isSessionAlive());
            // What never takes the session still answers.
            assertEquals(1L, push.stats().packetsSent());
            assertFalse(push.sessionId().isEmpty());
            push.cancelHandle().close();
            push.close();
            assertTrue(peer.awaitMethod("TEARDOWN"), "the close of a poisoned session wrote no TEARDOWN");
            assertEquals(1L, peer.rtpFramesRead.get());
        }
        // A teardown of a poisoned session runs and reports the TEARDOWN's result.
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            PushProbe.nPoison(push.nativeHandleForTest());
            push.teardown();
            assertTrue(peer.awaitMethod("TEARDOWN"));
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
        }
    }

    /** Every request of a push carries the configured user agent. */
    @Test
    @Timeout(30)
    void aPushSendsTheConfiguredUserAgent() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspClientConfig cfg = RtspClientConfig.builder(peer.url())
                .keepalive(false).userAgent("example-agent/1").build();
            try (RtspPushSession push = RtspClient.push(cfg, PushDescription.mp2t())) {
                assertEquals(List.of("ANNOUNCE", "SETUP", "RECORD"), peer.methods);
            }
            for (String head : peer.heads) {
                assertEquals("example-agent/1", RawRtspPeer.header(head, "User-Agent"), head);
            }
        }
    }

    /** {@code camera.invalid} resolves nowhere, so the session proves the name was not looked up. */
    @Test
    @Timeout(30)
    void aPushDialsTheAddressItIsGiven() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            String url = peer.url().replace("127.0.0.1", "camera.invalid");
            RtspClientConfig cfg = RtspClientConfig.builder(url).keepalive(false)
                .connectTo(List.of(InetAddress.getByName("127.0.0.1"))).build();
            try (RtspPushSession push = RtspClient.push(cfg, PushDescription.mp2t())) {
                assertTrue(push.isSessionAlive());
            }
            assertTrue(peer.heads.get(0).startsWith("ANNOUNCE " + url + " "), peer.heads.get(0));
        }
    }

    /** An {@code rtsps://} server that accepts and never answers the handshake. */
    @Test
    @Timeout(30)
    void aPushHandshakeThePeerNeverAnswersEndsAtTheConnectTimeout() throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 1, InetAddress.getLoopbackAddress())) {
            RtspClientConfig cfg = RtspClientConfig.builder(
                    "rtsps://127.0.0.1:" + ss.getLocalPort() + "/pub")
                .connectTimeoutMs(300).build();
            long t0 = System.nanoTime();
            RtspException e = assertThrows(RtspException.class,
                () -> RtspClient.push(cfg, PushDescription.mp2t()));
            long ms = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
            assertEquals(RtspException.Kind.IO, e.kind(), e.getMessage());
            // The default budget is 10 s: far above this bound.
            assertTrue(ms < scaledMs(5_000), "took " + ms + " ms");
        }
    }

    /**
     * A teardown that finds a conversion took the push tore nothing down: it throws
     * CLOSED, and the session's statistics keep following the push its new owner ends.
     */
    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aTeardownThatLostThePushToAConversionThrowsClosed() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            PushProbe.nTakeAsConversion(push.nativeHandleForTest());
            try {
                RtspException e = assertThrows(RtspException.class, push::teardown);
                assertEquals(RtspException.Kind.CLOSED, e.kind());
                // Nothing to wait for: the push this call would have ended is held above.
                assertFalse(peer.methods.contains("TEARDOWN"), "the teardown wrote a TEARDOWN");
                assertEquals(Optional.empty(), push.endReason());
                assertThrows(IllegalStateException.class, push::teardown);
            } finally {
                PushProbe.nCloseTaken();
            }
            assertTrue(peer.awaitMethod("TEARDOWN"), "the push's owner wrote no TEARDOWN");
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            assertEquals(1L, push.stats().packetsSent());
        }
    }

    /**
     * The same when the conversion has also claimed the session's key before the teardown
     * reaches its native: CLOSED, not {@code IllegalStateException}.
     */
    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aTeardownAfterAConversionClaimedTheKeyThrowsClosed() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            PushProbe.nTakeAsConversion(push.nativeHandleForTest());
            PushProbe.nRemoveKey(push.nativeHandleForTest());
            try {
                RtspException e = assertThrows(RtspException.class, push::teardown);
                assertEquals(RtspException.Kind.CLOSED, e.kind());
            } finally {
                PushProbe.nCloseTaken();
            }
            assertTrue(peer.awaitMethod("TEARDOWN"), "the push's owner wrote no TEARDOWN");
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
        }
    }

    /**
     * A close that finds a conversion took the push ends nothing and must not fix the
     * statistics: they keep following the push its new owner ends.
     */
    @Test
    @Timeout(30)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aCloseThatLostThePushToAConversionKeepsFollowingIt() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            PushProbe.nTakeAsConversion(push.nativeHandleForTest());
            try {
                push.close();
                assertEquals(Optional.empty(), push.endReason());
            } finally {
                PushProbe.nCloseTaken();
            }
            assertTrue(peer.awaitMethod("TEARDOWN"), "the push's owner wrote no TEARDOWN");
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            assertEquals(1L, push.stats().packetsSent());
        }
    }

    @Test
    @Timeout(60)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aSecondCloseKeepsTheValuesTheSessionEndedWith() throws Exception {
        for (String ending : List.of("close", "teardown")) {
            try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
                RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
                for (int i = 0; i < 5; i++) push.sendTs(NULL_BUNDLE);
                Side holder = Side.start("query-holder", () -> PushProbe.nHoldAsReader(push.nativeHandleForTest()));
                try {
                    assertTrue(waitUntil(PushProbe::nReaderHolds, scaledMs(5_000)), "the probe never held the session");
                    long rounds = PushProbe.nWaitRounds();
                    Side first = Side.start("first-" + ending, ending.equals("close") ? push::close : push::teardown);
                    // The first call has met the held session and has not ended it yet.
                    awaitWaitRound(first, rounds);
                    // A second close returns at once and must not fix the values early.
                    push.close();
                    assertEquals(Optional.empty(), push.endReason(), ending);
                    PushProbe.nRelease();
                    first.assertEndedNormally();
                } finally {
                    PushProbe.nRelease();
                }
                holder.assertEndedNormally();
                assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason(), ending);
                assertEquals(5L, push.stats().packetsSent(), ending);
                assertEquals(peer.rtpFramesRead.get(), push.stats().packetsSent(), ending);
            }
        }
    }

    @Test
    @Timeout(30)
    void finishAfterIntoSenderDeliversEveryPacket() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            Sender tx = push.intoSender();
            for (int i = 0; i < 20; i++) tx.sendBytes(NULL_BUNDLE);
            // Three packets the framing holds as a partial bundle.
            tx.sendBytes(java.util.Arrays.copyOf(NULL_BUNDLE, 3 * 188));
            tx.finish();
            assertTrue(peer.awaitMethod("TEARDOWN"), "finish() wrote no TEARDOWN");
            assertEquals(21L, peer.rtpFramesRead.get(), "a frame was lost before the TEARDOWN");
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            assertEquals(21L, push.stats().packetsSent());
            assertEquals(0L, push.stats().framesDroppedAtClose());
            // A later close writes nothing more and keeps the end.
            tx.close();
            assertEquals(1L, peer.methods.stream().filter("TEARDOWN"::equals).count());
            assertEquals(Optional.of(EndReason.CLEAN_TEARDOWN), push.endReason());
            push.close();
        }
    }

    // ── helpers ──────────────────────────────────────────────────────────────

    // ── How the close ended ─────────────────────────────────────────────────

    private static PushCloseOutcome outcome(RtspPushSession push) {
        return push.closeOutcome().orElseThrow(() -> new AssertionError("no close outcome"));
    }

    @Test
    @Timeout(30)
    void closeOutcomeIsEmptyWhileOpen() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            assertEquals(Optional.empty(), push.closeOutcome());
            push.sendTs(NULL_BUNDLE);
            assertEquals(Optional.empty(), push.closeOutcome());
            // A fired cancel is not a close.
            try (RtspCancelHandle h = push.cancelHandle()) {
                h.cancel();
            }
            assertEquals(Optional.empty(), push.closeOutcome());
            push.close();
            assertEquals(PushCloseOutcome.Kind.CANCELLED, outcome(push).kind());
            push.close();
            assertEquals(PushCloseOutcome.Kind.CANCELLED, outcome(push).kind(), "a second close changes nothing");
        }
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            push.close();
            PushCloseOutcome clean = outcome(push);
            assertEquals(PushCloseOutcome.Kind.CLEAN, clean.kind());
            assertEquals(java.util.OptionalInt.empty(), clean.status());
            assertEquals("", clean.detail());
        }
    }

    @Test
    @Timeout(30)
    void aMuxSenderFinishThenTheSessionReadsACleanClose() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (MuxSender tx = push.intoMuxSender(roundtripConfig())) {
                for (int i = 0; i < 10; i++) tx.sendVideo(syntheticH264Idr(), i * 3000L, true);
                assertEquals(Optional.empty(), push.closeOutcome());
                tx.finish();
                assertTrue(peer.awaitMethod("TEARDOWN"));
                assertEquals(PushCloseOutcome.Kind.CLEAN, outcome(push).kind());
            }
            // The sender's close after its finish closes nothing more: the first close is kept.
            assertEquals(PushCloseOutcome.Kind.CLEAN, outcome(push).kind());
            push.close();
            assertEquals(PushCloseOutcome.Kind.CLEAN, outcome(push).kind(), "kept after this object's close");
        }
    }

    @Test
    @Timeout(30)
    void aRefusedTeardownIsReadWithItsStatus() throws Exception {
        // Through a sender's finish(), which reports nothing of it.
        try (ScriptedRecordServer peer = new ScriptedRecordServer(501, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (MuxSender tx = push.intoMuxSender(roundtripConfig())) {
                tx.sendVideo(syntheticH264Idr(), 0L, true);
                tx.finish();
            }
            PushCloseOutcome o = outcome(push);
            assertEquals(PushCloseOutcome.Kind.TEARDOWN_REFUSED, o.kind());
            assertEquals(java.util.OptionalInt.of(501), o.status());
            assertEquals("Refused", o.detail());
            push.close();
            assertEquals(o, outcome(push));
        }
        // Through teardown(), which throws it: the outcome says the same.
        try (ScriptedRecordServer peer = new ScriptedRecordServer(501, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            push.sendTs(NULL_BUNDLE);
            RtspException e = assertThrows(RtspException.class, push::teardown);
            assertEquals(RtspException.Kind.PROTOCOL, e.kind());
            PushCloseOutcome o = outcome(push);
            assertEquals(PushCloseOutcome.Kind.TEARDOWN_REFUSED, o.kind());
            assertEquals(java.util.OptionalInt.of(501), o.status());
            push.close();
        }
    }

    @Test
    @Timeout(30)
    void closeOutcomeAfterIntoSenderAndFinish() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (Sender tx = push.intoSender()) {
                for (int i = 0; i < 3; i++) tx.sendBytes(NULL_BUNDLE);
                tx.finish();
                assertEquals(PushCloseOutcome.Kind.CLEAN, outcome(push).kind());
            }
            assertEquals(PushCloseOutcome.Kind.CLEAN, outcome(push).kind());
            push.close();
            assertEquals(PushCloseOutcome.Kind.CLEAN, outcome(push).kind());
        }
        // A sender's close() alone cancels first: the outcome says so.
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (Sender tx = push.intoSender()) {
                tx.sendBytes(NULL_BUNDLE);
            }
            assertEquals(PushCloseOutcome.Kind.CANCELLED, outcome(push).kind());
            push.close();
            assertEquals(PushCloseOutcome.Kind.CANCELLED, outcome(push).kind());
        }
    }

    @Test
    @Timeout(30)
    void closeOutcomeNeverWaitsBehindAParkedSend() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true);
             RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t())) {
            Sending sending = Sending.start(push);
            sending.awaitParked();
            awaitInNative(sending.thread, "nSendTs", scaledMs(5_000));
            AtomicReference<Optional<PushCloseOutcome>> got = new AtomicReference<>();
            Side reading = Side.start("reading", () -> got.set(push.closeOutcome()));
            reading.thread.join(scaledMs(2_500));
            assertFalse(reading.thread.isAlive(), "closeOutcome() waited for the parked send");
            reading.assertEndedNormally();
            assertEquals(Optional.empty(), got.get());
            assertTrue(sending.thread.isAlive(), "the send ended before the answer");
            try (RtspCancelHandle h = push.cancelHandle()) {
                h.cancel();
            }
            assertTrue(sending.join(scaledMs(5_000)), "the parked send did not end");
        }
    }

    /**
     * What a server that reads nothing leaves in the client's kernel is bounded by the send
     * buffer the system grants for {@code sndbuf}: read from the client's row in
     * {@code /proc/self/net/tcp} (its {@code tx_queue}), the one place a JVM sees another
     * library's socket.
     */
    @Test
    @Timeout(30)
    void aServerThatReadsNothingHoldsAtMostTheSendBuffer() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true);
             RtspPushSession push = RtspClient.push(
                 RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024).build(),
                 PushDescription.mp2t())) {
            Sending sending = Sending.start(push);
            sending.awaitParked();
            long queued = steadyTxQueue(peer.clientPort(), peer.serverPort());
            assertTrue(queued > 0 && queued < 1024 * 1024, "tx_queue " + queued + " bytes");
            try (RtspCancelHandle h = push.cancelHandle()) {
                h.cancel();
            }
            assertTrue(sending.join(scaledMs(5_000)), "the parked send did not end");
        }
    }

    /**
     * The caller's cancel of a push to a server that reads nothing, with a send parked,
     * then {@code close()}: the kernel still holds bytes it has not sent, so the connection
     * is reset. The client's socket is gone at once, never left closing in order
     * ({@code FIN_WAIT1}), and the server, once it reads again, reads a reset.
     */
    @Test
    @Timeout(30)
    void aCancelledPushToAServerThatReadsNothingIsReset() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(
                RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024).build(),
                PushDescription.mp2t());
            Sending sending = Sending.start(push);
            sending.awaitParked();
            int local = peer.clientPort();
            int remote = peer.serverPort();
            steadyTxQueue(local, remote);
            try (RtspCancelHandle h = push.cancelHandle()) {
                h.cancel();
            }
            assertTrue(sending.join(scaledMs(5_000)), "the parked send did not end");
            push.close();
            awaitRowGone(local, remote);
            assertTrue(peer.readToTheEnd().contains("Connection reset"), peer.readToTheEnd());
        }
    }

    /**
     * {@code close()} with a send parked and no cancel from the caller wakes the send
     * itself and closes in order: the server reads what the kernel held and then a clean
     * end.
     */
    @Test
    @Timeout(30)
    void closeWhileASendIsParkedClosesInOrder() throws Exception {
        assumeTrue(isLinux(), "the kernel holds the unsent bytes long enough on Linux");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(
                RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024).build(),
                PushDescription.mp2t());
            Sending sending = Sending.start(push);
            sending.awaitParked();
            steadyTxQueue(peer.clientPort(), peer.serverPort());
            push.close();
            assertTrue(sending.join(scaledMs(5_000)), "the parked send did not end");
            assertEquals(ScriptedRecordServer.CLEAN_END, peer.readToTheEnd());
        }
    }

    /**
     * A handle kept past an answered {@code teardown()}: its cancel finds the session over
     * and changes nothing. {@code close()} throws nothing, and the server read the TEARDOWN
     * and then a clean end. The push has ended before the cancel, so no ending is read
     * after it: whose cancel counts at an end is for the tests around this one.
     */
    @Test
    @Timeout(30)
    void aCancelAfterAnAnsweredTeardownChangesNothing() throws Exception {
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, false)) {
            RtspPushSession push = RtspClient.push(peer.config(), PushDescription.mp2t());
            try (RtspCancelHandle h = push.cancelHandle()) {
                for (int i = 0; i < 8; i++) {
                    push.sendTs(NULL_BUNDLE);
                }
                push.teardown();
                h.cancel();
                push.close();
            }
            assertEquals(ScriptedRecordServer.CLEAN_END, peer.readToTheEnd());
            assertTrue(peer.methods.contains("TEARDOWN"), peer.methods.toString());
        }
    }

    /**
     * Without the kernel's unsent count (macOS, Windows) the caller's cancel and
     * {@code close()} end the connection in order: the server reads what the kernel held
     * and then a clean end.
     */
    @Test
    @Timeout(30)
    void aCancelledPushToAServerThatReadsNothingClosesInOrderOffLinux() throws Exception {
        assumeFalse(isLinux(), "on Linux the caller's cancel resets");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(
                RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024).build(),
                PushDescription.mp2t());
            Sending sending = Sending.start(push);
            sending.awaitParked();
            try (RtspCancelHandle h = push.cancelHandle()) {
                h.cancel();
            }
            assertTrue(sending.join(scaledMs(5_000)), "the parked send did not end");
            push.close();
            assertEquals(ScriptedRecordServer.CLEAN_END, peer.readToTheEnd());
        }
    }

    /**
     * A cancel handle taken from the session before {@code intoSender()} or
     * {@code intoMuxSender()} stays the caller's: fired, then the shell's {@code close()}
     * (what try-with-resources calls), and the connection whose kernel holds unsent bytes
     * is reset.
     */
    @Test
    @Timeout(60)
    void aHandleTakenBeforeTheConversionResetsTheShellsClose() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        for (boolean mux : new boolean[] {false, true}) {
            try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
                RtspPushSession push = RtspClient.push(stoppedReaderConfig(peer), PushDescription.mp2t());
                try (RtspCancelHandle h = push.cancelHandle()) {
                    fillTheKernel(push, peer);
                    try (AutoCloseable shell = convert(push, mux)) {
                        h.cancel();
                    }
                }
                awaitRowGone(peer.clientPort(), peer.serverPort());
                String ended = peer.readToTheEnd();
                assertTrue(ended.contains("Connection reset"), (mux ? "MuxSender: " : "Sender: ") + ended);
                push.close();
            }
        }
    }

    /** The shell's own cancel handle fired, then its {@code close()}: a reset. */
    @Test
    @Timeout(60)
    void theShellsOwnHandleResetsItsClose() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        for (boolean mux : new boolean[] {false, true}) {
            try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
                RtspPushSession push = RtspClient.push(stoppedReaderConfig(peer), PushDescription.mp2t());
                fillTheKernel(push, peer);
                if (mux) {
                    try (MuxSender tx = push.intoMuxSender(roundtripConfig());
                         CancelHandle c = tx.cancelHandle()) {
                        c.cancel();
                    }
                } else {
                    try (Sender tx = push.intoSender(); CancelHandle c = tx.cancelHandle()) {
                        c.cancel();
                    }
                }
                awaitRowGone(peer.clientPort(), peer.serverPort());
                String ended = peer.readToTheEnd();
                assertTrue(ended.contains("Connection reset"), (mux ? "MuxSender: " : "Sender: ") + ended);
                push.close();
            }
        }
    }

    /**
     * A session handle taken and never fired: the shell's {@code close()} ends the
     * connection in order although the kernel holds unsent bytes.
     */
    @Test
    @Timeout(60)
    void aShellClosedWithoutACancelEndsItsPushInOrder() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        for (boolean mux : new boolean[] {false, true}) {
            try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
                RtspPushSession push = RtspClient.push(stoppedReaderConfig(peer), PushDescription.mp2t());
                try (RtspCancelHandle neverFired = push.cancelHandle()) {
                    fillTheKernel(push, peer);
                    convert(push, mux).close();
                }
                awaitFinWait1(peer.clientPort(), peer.serverPort());
                assertEquals(ScriptedRecordServer.CLEAN_END, peer.readToTheEnd(), mux ? "MuxSender" : "Sender");
                push.close();
            }
        }
    }

    /**
     * The session's handle fired once the shell's {@code close()} has woken the push, so
     * after that close read whose cancel it was: the connection ends in order and the
     * close returns once, without an exception.
     */
    @Test
    @Timeout(30)
    void aSessionHandleFiredAfterTheShellsCloseBeganEndsInOrder() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(stoppedReaderConfig(peer), PushDescription.mp2t());
            try (RtspCancelHandle h = push.cancelHandle()) {
                fillTheKernel(push, peer);
                Sender tx = push.intoSender();
                try (CancelHandle own = tx.cancelHandle()) {
                    Side closing = Side.start("shell-close", tx::close);
                    assertTrue(waitUntil(own::isCancelled, scaledMs(5_000)), "the close never woke the push");
                    h.cancel();
                    closing.assertEndedNormally();
                }
            }
            awaitFinWait1(peer.clientPort(), peer.serverPort());
            assertEquals(ScriptedRecordServer.CLEAN_END, peer.readToTheEnd());
            push.close();
        }
    }

    /**
     * {@code close()} on a push whose server reads nothing returns before
     * {@code undeliveredTimeoutMs}; the connection is reset when it has passed, and the closed
     * session's {@code stats()} says how many bytes were not acknowledged.
     */
    @Test
    @Timeout(30)
    void undeliveredTimeoutResetsAndIsCounted() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(
                RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024)
                    .undeliveredTimeoutMs(2_000).build(),
                PushDescription.mp2t());
            fillTheKernel(push, peer);
            push.close();
            awaitFinWait1(peer.clientPort(), peer.serverPort());
            assertEquals(0L, push.stats().undeliveredBytes(), "counted before the timeout");
            assertTrue(waitUntil(() -> push.stats().undeliveredBytes() > 0, scaledMs(10_000)),
                "nothing counted");
            assertEquals(Optional.empty(), rowState(peer.clientPort(), peer.serverPort()));
            assertTrue(push.stats().undeliveredBytes() > 50_000, push.stats().toString());
            assertTrue(peer.readToTheEnd().contains("Connection reset"), peer.readToTheEnd());

            // A session opened once the value is final frees the closed one's native
            // reader; the closed session still answers.
            RtspPushStats settled = push.stats();
            AtomicLong reader = statsReader(push);
            assertTrue(reader.get() != 0, "freed while the value could change");
            assertTrue(waitUntil(() -> {
                openAndCloseAnotherSession();
                return reader.get() == 0;
            }, scaledMs(10_000)), "the reader was never freed");
            assertEquals(settled, push.stats());
            assertTrue(push.endReason().isPresent());
            assertTrue(push.closeOutcome().isPresent());
        }
    }

    /**
     * {@code connectTo} and {@code undeliveredTimeoutMs} in one config: the URL's host resolves
     * nowhere, and the reset comes before the default 10 s.
     */
    @Test
    @Timeout(30)
    void aPushToGivenAddressesHasTheUndeliveredTimeoutToo() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspClientConfig config = RtspClientConfig
                .builder(peer.url().replace("127.0.0.1", "camera.invalid"))
                .keepalive(false).sndbuf(256 * 1024)
                .connectTo(List.of(InetAddress.getByName("127.0.0.1")))
                .undeliveredTimeoutMs(1_000).build();
            assertTrue(config.toString().endsWith("connectTo=[127.0.0.1], undeliveredTimeoutMs=1000)"),
                config.toString());
            RtspPushSession push = RtspClient.push(config, PushDescription.mp2t());
            fillTheKernel(push, peer);
            push.close();
            long closed = System.nanoTime();
            assertTrue(waitUntil(() -> push.stats().undeliveredBytes() > 0, scaledMs(10_000)),
                "nothing counted");
            assertTrue(System.nanoTime() - closed < TimeUnit.SECONDS.toNanos(9), "the default timeout");
            assertTrue(peer.readToTheEnd().contains("Connection reset"), peer.readToTheEnd());
        }
    }

    /**
     * A session closed before the sender it was converted into: the sender ends the push
     * later than the timeout after the session's close, and the closed session still
     * answers with what was not acknowledged. Its native reader is freed after that.
     */
    @Test
    @Timeout(40)
    void aSessionClosedBeforeItsSenderStillCountsWhatTheSendersEndLost() throws Exception {
        assumeTrue(isLinux(), "reads the client's socket in /proc/self/net/tcp");
        try (ScriptedRecordServer peer = new ScriptedRecordServer(200, true)) {
            RtspPushSession push = RtspClient.push(
                RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024)
                    .undeliveredTimeoutMs(1_000).build(),
                PushDescription.mp2t());
            fillTheKernel(push, peer);
            AtomicLong reader = statsReader(push);
            Sender tx = push.intoSender();
            push.close();
            // Past the timeout and its margin, counted from the session's close; a session
            // opened and closed then frees the readers of those that are done.
            Thread.sleep(3_300);
            openAndCloseAnotherSession();
            assertTrue(reader.get() != 0, "freed while the sender is open");
            tx.close();
            assertTrue(waitUntil(() -> push.stats().undeliveredBytes() > 50_000, scaledMs(10_000)),
                "nothing counted: " + push.stats());
            RtspPushStats settled = push.stats();
            assertTrue(waitUntil(() -> {
                openAndCloseAnotherSession();
                return reader.get() == 0;
            }, scaledMs(10_000)), "the reader was never freed");
            assertEquals(settled, push.stats());
        }
    }

    private static AtomicLong statsReader(RtspPushSession push) throws Exception {
        java.lang.reflect.Field key = RtspPushSession.class.getDeclaredField("statsKey");
        key.setAccessible(true);
        return (AtomicLong) key.get(push);
    }

    private static void openAndCloseAnotherSession() {
        try (ScriptedRecordServer other = new ScriptedRecordServer(200, false)) {
            RtspClient.push(other.config(), PushDescription.mp2t()).close();
        } catch (Exception e) {
            throw new AssertionError(e);
        }
    }

    private static RtspClientConfig stoppedReaderConfig(ScriptedRecordServer peer) {
        return RtspClientConfig.builder(peer.url()).keepalive(false).sndbuf(256 * 1024).build();
    }

    private static AutoCloseable convert(RtspPushSession push, boolean mux) throws Exception {
        return mux ? push.intoMuxSender(roundtripConfig()) : push.intoSender();
    }

    /**
     * Send 100 bundles to a server that stopped reading (they fit in the client's buffers
     * without a send parking), then wait until the kernel holds bytes it has not sent.
     */
    private static void fillTheKernel(RtspPushSession push, ScriptedRecordServer peer) throws Exception {
        for (int i = 0; i < 100; i++) {
            push.sendTs(NULL_BUNDLE);
        }
        steadyTxQueue(peer.clientPort(), peer.serverPort());
    }

    /**
     * Wait until the client's row of the connection is in {@code FIN_WAIT1}: closed in
     * order with bytes unsent. A row already gone (a reset) fails at once.
     */
    private static void awaitFinWait1(int local, int remote) throws Exception {
        long deadline = System.nanoTime() + scaledMs(5_000) * 1_000_000L;
        while (true) {
            Optional<String> state = rowState(local, remote);
            assertTrue(state.isPresent(), "the client's socket is gone (a reset)");
            if (state.get().equals("04")) return;
            assertTrue(System.nanoTime() < deadline, "the client's socket stayed: " + state.get());
            Thread.sleep(5);
        }
    }

    /**
     * Wait until the client's row of the connection from {@code local} to {@code remote} is
     * gone from {@code /proc/self/net/tcp}, as a reset leaves it; a row in {@code FIN_WAIT1}
     * (closed in order with bytes unsent) fails at once.
     */
    private static void awaitRowGone(int local, int remote) throws Exception {
        long deadline = System.nanoTime() + scaledMs(5_000) * 1_000_000L;
        while (true) {
            Optional<String> state = rowState(local, remote);
            if (state.isEmpty()) return;
            assertFalse(state.get().equals("04"), "closed in order (FIN_WAIT1)");
            assertTrue(System.nanoTime() < deadline, "the client's socket stayed: " + state.get());
            Thread.sleep(5);
        }
    }

    /** The state of the IPv4 connection from {@code local} to {@code remote}, if any. */
    private static Optional<String> rowState(int local, int remote) throws IOException {
        String localHex = String.format(":%04X", local);
        String remoteHex = String.format(":%04X", remote);
        for (String line : java.nio.file.Files.readAllLines(java.nio.file.Path.of("/proc/self/net/tcp"))) {
            String[] f = line.trim().split("\\s+");
            if (f.length > 3 && f[1].endsWith(localHex) && f[2].endsWith(remoteHex)) {
                return Optional.of(f[3]);
            }
        }
        return Optional.empty();
    }

    /**
     * The {@code tx_queue} once it is not zero and has stopped growing (three reads 20 ms
     * apart). A starved client thread can have the send parked before the kernel has taken
     * a byte, and what the kernel took early the server has acknowledged.
     */
    private static long steadyTxQueue(int local, int remote) throws Exception {
        long deadline = System.nanoTime() + scaledMs(5_000) * 1_000_000L;
        long last = txQueue(local, remote);
        int steady = 0;
        while (steady < 3) {
            assertTrue(System.nanoTime() < deadline, "tx_queue never full and steady: " + last);
            Thread.sleep(20);
            long now = txQueue(local, remote);
            steady = now > 0 && now == last ? steady + 1 : 0;
            last = now;
        }
        return last;
    }

    /** The {@code tx_queue} of the IPv4 connection from {@code local} to {@code remote}. */
    private static long txQueue(int local, int remote) throws IOException {
        String localHex = String.format(":%04X", local);
        String remoteHex = String.format(":%04X", remote);
        for (String line : java.nio.file.Files.readAllLines(java.nio.file.Path.of("/proc/self/net/tcp"))) {
            String[] f = line.trim().split("\\s+");
            if (f.length > 4 && f[1].endsWith(localHex) && f[2].endsWith(remoteHex)) {
                return Long.parseLong(f[4].substring(0, f[4].indexOf(':')), 16);
            }
        }
        throw new AssertionError("no row for port " + local + " -> " + remote);
    }

    private static void assumeLinux() {
        assumeTrue(isLinux(), "RTSP publish mounts gated to Linux (real sockets + tokio runtime)");
    }

    private static RtspClientConfig serverConfig(RtspServer server) {
        int port = server.localAddr().orElseThrow().getPort();
        return RtspClientConfig.builder("rtsp://127.0.0.1:" + port + "/pub").keepalive(false).build();
    }

    @FunctionalInterface
    private interface Call { void run() throws Exception; }

    /** A call on a daemon thread; the assertions join it with a deadline. */
    private static final class Side {
        final Thread thread;
        final AtomicReference<Throwable> error = new AtomicReference<>();

        private Side(String name, Call call) {
            thread = new Thread(() -> {
                try {
                    call.run();
                } catch (Throwable t) {
                    error.set(t);
                }
            }, name);
            thread.setDaemon(true);
        }

        static Side start(String name, Call call) {
            Side s = new Side(name, call);
            s.thread.start();
            return s;
        }

        /** Join (up to 5 s, scaled) and return what the call threw, or null. */
        Throwable endedWith() throws InterruptedException {
            thread.join(scaledMs(5_000));
            assertFalse(thread.isAlive(), thread.getName() + " did not end");
            return error.get();
        }

        void assertEndedNormally() throws InterruptedException {
            Throwable t = endedWith();
            if (t != null) throw new AssertionError(thread.getName() + " threw", t);
        }
    }

    /**
     * Wait (up to 5 s, scaled) until the close or conversion on {@code side} has met the
     * session held by the probe: the probe's wait-round count has passed {@code before}.
     */
    private static void awaitWaitRound(Side side, long before) throws InterruptedException {
        Thread t = side.thread;
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(scaledMs(5_000));
        while (System.nanoTime() < deadline) {
            if (PushProbe.nWaitRounds() > before) return;
            if (!t.isAlive()) {
                throw new AssertionError(t.getName() + " ended before it met the held session", side.error.get());
            }
            Thread.sleep(2);
        }
        fail(t.getName() + " never met the held session");
    }

    /**
     * Access unit {@code i}: the first a key frame behind its SPS and PPS, the rest P
     * slices; each slice is large enough to be fragmented.
     */
    private static byte[] accessUnit(int i) {
        ByteArrayOutputStream au = new ByteArrayOutputStream();
        byte[] slice = new byte[3_001];
        slice[0] = (byte) (i == 0 ? 0x65 : 0x41);
        for (int k = 1; k < slice.length; k++) slice[k] = (byte) ((k % 250) + 1);
        byte[][] nals = i == 0 ? new byte[][] {SPS, PPS, slice} : new byte[][] {slice};
        for (byte[] nal : nals) {
            au.writeBytes(new byte[] {0, 0, 0, 1});
            au.writeBytes(nal);
        }
        return au.toByteArray();
    }

    /** A thread that sends {@link #NULL_BUNDLE} until a send throws. */
    private static final class Sending {
        final AtomicLong sent = new AtomicLong();
        final AtomicReference<Throwable> error = new AtomicReference<>();
        Thread thread;

        static Sending start(RtspPushSession push) {
            Sending s = new Sending();
            s.thread = new Thread(() -> {
                try {
                    while (true) {
                        push.sendTs(NULL_BUNDLE);
                        s.sent.incrementAndGet();
                    }
                } catch (Throwable t) {
                    s.error.set(t);
                }
            }, "push-sender");
            s.thread.setDaemon(true);
            s.thread.start();
            return s;
        }

        /**
         * Wait until a send is parked: no send has returned for 300 ms and the thread is
         * inside the native send. Fails if the sender ends first (the client's 5 s write
         * stall ends it); otherwise the test's own timeout bounds the wait.
         */
        void awaitParked() throws InterruptedException {
            long last = -1;
            long stillSince = System.nanoTime();
            while (true) {
                if (!thread.isAlive()) fail("the sender ended before it parked: " + error.get());
                long now = sent.get();
                if (now != last) {
                    last = now;
                    stillSince = System.nanoTime();
                } else if (System.nanoTime() - stillSince >= TimeUnit.MILLISECONDS.toNanos(300)) {
                    StackTraceElement[] st = thread.getStackTrace();
                    if (st.length > 0 && st[0].isNativeMethod() && st[0].getMethodName().equals("nSendTs")) {
                        return;
                    }
                }
                Thread.sleep(10);
            }
        }

        boolean join(long ms) throws InterruptedException {
            thread.join(ms);
            return !thread.isAlive();
        }
    }

    /**
     * A one-connection RTSP server that takes a publisher: ANNOUNCE, SETUP (echoing the
     * client's interleaved transport) and RECORD get {@code 200}, TEARDOWN the status the
     * test chose. It reads and counts the client's interleaved frames, or, when asked,
     * stops reading once it has answered RECORD so the client's sends back up.
     */
    static final class ScriptedRecordServer implements AutoCloseable {
        static final String SESSION = "5EC0DE01";
        /** What {@link #readToTheEnd()} reports for the clean end of an in-order close. */
        static final String CLEAN_END = "a clean end";

        private final ServerSocket listener;
        private final Thread thread;
        private final int teardownStatus;
        private final boolean stopReadingAfterRecord;
        private final boolean answerPause;
        private final CountDownLatch release = new CountDownLatch(1);
        /** Set by {@link #resumeReading()}: the server reads on once released. */
        private volatile boolean resume;
        /** Set by {@link #readToTheEnd()}: once released, the server reads and answers nothing. */
        private volatile boolean drain;
        /** How the server's reading ended: {@link #CLEAN_END}, or what ended it. */
        private final CompletableFuture<String> ended = new CompletableFuture<>();
        private volatile Socket conn;
        /** The methods of the requests read, in order. */
        final List<String> methods = new CopyOnWriteArrayList<>();
        /** The heads of the requests read, in order. */
        final List<String> heads = new CopyOnWriteArrayList<>();
        /** Interleaved frames read. */
        final AtomicLong framesRead = new AtomicLong();
        /** Interleaved frames read on an even (RTP) channel. */
        final AtomicLong rtpFramesRead = new AtomicLong();

        ScriptedRecordServer(int teardownStatus, boolean stopReadingAfterRecord) throws IOException {
            this(teardownStatus, stopReadingAfterRecord, true);
        }

        /** As above; with {@code answerPause} false a PAUSE is read and never answered. */
        ScriptedRecordServer(int teardownStatus, boolean stopReadingAfterRecord, boolean answerPause)
                throws IOException {
            this.teardownStatus = teardownStatus;
            this.stopReadingAfterRecord = stopReadingAfterRecord;
            this.answerPause = answerPause;
            this.listener = new ServerSocket();
            // A small receive buffer: a server that stops reading backs the client up sooner.
            listener.setReceiveBufferSize(4096);
            listener.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 1);
            this.thread = new Thread(this::serve, "scripted-record-server");
            thread.setDaemon(true);
            thread.start();
        }

        String url() {
            return "rtsp://127.0.0.1:" + listener.getLocalPort() + "/pub";
        }

        int serverPort() {
            return listener.getLocalPort();
        }

        /** The client's local port: the accepted socket's remote port. */
        int clientPort() {
            return conn.getPort();
        }

        RtspClientConfig config() {
            return RtspClientConfig.builder(url()).keepalive(false).build();
        }

        /** Wait up to 5 s (scaled) until {@code method} has been read. */
        boolean awaitMethod(String method) throws InterruptedException {
            return awaitMethod(method, 1);
        }

        /** Wait up to 5 s (scaled) until {@code method} has been read {@code count} times. */
        boolean awaitMethod(String method, int count) throws InterruptedException {
            return waitUntil(() -> methods.stream().filter(method::equals).count() >= count, scaledMs(5_000));
        }

        /** A server that stopped reading after RECORD reads and answers again. */
        void resumeReading() {
            resume = true;
            release.countDown();
        }

        /**
         * How the server's reading ended: {@link #CLEAN_END}, or the exception that ended
         * it. A server that stopped reading after RECORD first reads to the end of the
         * connection, answering nothing. Waits up to 10 s (scaled).
         */
        String readToTheEnd() throws Exception {
            drain = true;
            release.countDown();
            return ended.get(scaledMs(10_000), TimeUnit.MILLISECONDS);
        }

        @Override public void close() throws Exception {
            release.countDown();
            listener.close();
            Socket s = conn;
            if (s != null) s.close();
            thread.join(5_000);
            if (thread.isAlive()) throw new AssertionError("the scripted server's thread did not end");
        }

        private void serve() {
            try (Socket sock = listener.accept()) {
                conn = sock;
                sock.setSoTimeout(30_000);
                DataInputStream in = new DataInputStream(sock.getInputStream());
                OutputStream out = sock.getOutputStream();
                while (true) {
                    int first = in.read();
                    if (first == -1) {
                        ended.complete(CLEAN_END);
                        return;
                    }
                    if (first == '$') {
                        int channel = in.readUnsignedByte();
                        in.skipNBytes(in.readUnsignedShort());
                        framesRead.incrementAndGet();
                        if (channel % 2 == 0) rtpFramesRead.incrementAndGet();
                        continue;
                    }
                    String req = (char) first + readHead(in);
                    int length = contentLength(req);
                    if (length > 0) in.skipNBytes(length);
                    String method = req.split(" ", 2)[0];
                    heads.add(req);
                    methods.add(method);
                    int status = 200;
                    String extra = "";
                    switch (method) {
                        case "SETUP" -> extra = "Session: " + SESSION + ";timeout=60\r\nTransport: "
                            + RawRtspPeer.header(req, "Transport") + "\r\n";
                        case "RECORD", "PAUSE" -> extra = "Session: " + SESSION + "\r\n";
                        case "TEARDOWN" -> status = teardownStatus;
                        default -> { }
                    }
                    if (method.equals("PAUSE") && !answerPause) continue;
                    String cseq = RawRtspPeer.header(req, "CSeq");
                    out.write(("RTSP/1.0 " + status + " " + (status == 200 ? "OK" : "Refused")
                        + "\r\nCSeq: " + cseq + "\r\n" + extra + "\r\n").getBytes(StandardCharsets.US_ASCII));
                    out.flush();
                    if (method.equals("RECORD") && stopReadingAfterRecord) {
                        release.await();
                        if (drain) {
                            byte[] chunk = new byte[64 * 1024];
                            while (in.read(chunk) != -1) { }
                            ended.complete(CLEAN_END);
                            return;
                        }
                        if (!resume) return;
                    }
                }
            } catch (Exception e) {
                // The client closed the connection, or close() closed the sockets.
                ended.complete(e.toString());
            }
        }

        /** The rest of a request's head, through CRLFCRLF. */
        private static String readHead(InputStream in) throws IOException {
            StringBuilder sb = new StringBuilder();
            int b;
            while ((b = in.read()) != -1) {
                sb.append((char) b);
                if (sb.length() >= 4 && sb.substring(sb.length() - 4).equals("\r\n\r\n")) break;
            }
            return sb.toString();
        }

        private static int contentLength(String head) {
            String v = RawRtspPeer.header(head, "Content-Length");
            return v.isEmpty() ? 0 : Integer.parseInt(v);
        }
    }
}
