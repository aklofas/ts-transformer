package org.tstrans.webrtc;

import static org.junit.jupiter.api.Assertions.*;
import static org.junit.jupiter.api.Assumptions.assumeTrue;
import static org.tstrans.TestSupport.isLinux;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.condition.EnabledIfSystemProperty;
import org.tstrans.internal.WebrtcProbe;

/**
 * A real WebRTC viewer plays a mount fed from Java. The viewer is the Rust
 * test viewer of tst-webrtc's loopback tests, reached through a jni-test-hooks
 * probe, because a WHEP client in Java would be a second implementation.
 */
class WhepServerLoopbackTest {
    /** The 30-frame H.264 GOP of tst-webrtc's fixtures, split at each AUD. */
    static List<byte[]> gop() throws Exception {
        byte[] all = Files.readAllBytes(Path.of(System.getProperty("user.dir"), "..", "..",
            "crates/tst-webrtc/tests/fixtures/h264/gop.h264").normalize());
        List<Integer> aud = new ArrayList<>();
        for (int i = 0; i + 4 < all.length; i++) {
            if (all[i] == 0 && all[i + 1] == 0 && all[i + 2] == 0 && all[i + 3] == 1
                    && (all[i + 4] & 0x1f) == 9) {
                aud.add(i);
            }
        }
        List<byte[]> aus = new ArrayList<>();
        for (int k = 0; k < aud.size(); k++) {
            int end = k + 1 < aud.size() ? aud.get(k + 1) : all.length;
            aus.add(java.util.Arrays.copyOfRange(all, aud.get(k), end));
        }
        return aus;
    }

    @Test @Timeout(60)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aViewerReceivesFramesPushedFromJava() throws Exception {
        assumeTrue(isLinux(), "live WebRTC loopback gated to Linux");
        List<byte[]> aus = gop();
        assertEquals(30, aus.size());
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            // A viewer joins at a keyframe, so the pusher loops the GOP until the
            // probe returns; a viewer that connects late still gets the next IDR.
            AtomicBoolean done = new AtomicBoolean();
            AtomicReference<Throwable> pushFailure = new AtomicReference<>();
            Thread pusher = new Thread(() -> {
                long pts = 0;
                try {
                    while (!done.get()) {
                        for (int i = 0; i < aus.size() && !done.get(); i++) {
                            m.pushVideo(aus.get(i), pts, i == 0);
                            pts += 3000;
                            Thread.sleep(33);
                        }
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                } catch (Throwable t) {
                    pushFailure.set(t);
                }
            }, "whep-pusher");
            pusher.setDaemon(true);
            pusher.start();
            // Samples the session records while the viewer is attached, so the native
            // record builder runs on a live session.
            List<SessionStats> seen = java.util.Collections.synchronizedList(new ArrayList<>());
            AtomicReference<Throwable> sampleFailure = new AtomicReference<>();
            Thread sampler = new Thread(() -> {
                try {
                    while (!done.get()) {
                        seen.addAll(m.sessions());
                        Thread.sleep(20);
                    }
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                } catch (Throwable t) {
                    sampleFailure.set(t);
                }
            }, "whep-session-sampler");
            sampler.setDaemon(true);
            sampler.start();
            int frames;
            try {
                frames = WebrtcProbe.nLoopbackViewerProbe(s.nativeHandleForTest(), "/cam", false);
                seen.addAll(m.sessions());
            } finally {
                done.set(true);
                pusher.join(5_000);
                sampler.join(5_000);
            }
            assertNull(pushFailure.get(), () -> "push failed: " + pushFailure.get());
            assertNull(sampleFailure.get(), () -> "sessions() failed: " + sampleFailure.get());
            assertFalse(seen.isEmpty(), "no session record was read while the viewer was attached");
            synchronized (seen) {
                for (SessionStats st : seen) {
                    assertEquals("/cam", st.mountPath());
                    assertTrue(st.klvDcSkippedUnopened() >= 0, st.toString());
                    // A connected session has a selected pair: its viewer's address.
                    if (st.connectedFor().isPresent()) {
                        assertTrue(st.remoteAddr().isPresent(), st.toString());
                    }
                    st.remoteAddr().ifPresent(a ->
                        assertEquals("127.0.0.1", a.getAddress().getHostAddress(), st.toString()));
                }
            }
            // Ending the mount's sessions returns how many were open; the mount stays.
            int open = m.sessions().size();
            assertTrue(open > 0, "the session was gone before it could be ended");
            assertEquals(open, s.endSessions("/cam"));
            assertEquals("/cam", m.mountPath());
            assertTrue(frames > 0, "the viewer received no frame");
            assertTrue(m.stats().framesPushed() > 0);
            assertTrue(s.stats().rtpPacketsSent() > 0);
            assertEquals(1L, s.stats().sessionsTotal());
        }
    }

    /** A UAS Datalink local set with no items: its 16-byte key and a zero length. */
    private static final byte[] KLV = {
        0x06, 0x0e, 0x2b, 0x34, 0x02, 0x0b, 0x01, 0x01,
        0x0e, 0x01, 0x03, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00};

    /** Loops the GOP on {@code m} with one KLV record per frame until {@code done}. */
    private static Thread pushVideoAndKlv(MountHandle m, AtomicBoolean done,
            AtomicReference<Throwable> failure) throws Exception {
        List<byte[]> aus = gop();
        Thread pusher = new Thread(() -> {
            long pts = 0;
            try {
                while (!done.get()) {
                    for (int i = 0; i < aus.size() && !done.get(); i++) {
                        m.pushKlv(KLV, pts, 0);
                        m.pushVideo(aus.get(i), pts, i == 0);
                        pts += 3000;
                        Thread.sleep(33);
                    }
                }
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            } catch (Throwable t) {
                failure.set(t);
            }
        }, "whep-pusher");
        pusher.setDaemon(true);
        pusher.start();
        return pusher;
    }

    private static SessionStats onlySession(MountHandle m) {
        List<SessionStats> sessions = m.sessions();
        assertEquals(1, sessions.size(), sessions::toString);
        return sessions.get(0);
    }

    @Test @Timeout(60)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aViewerWithoutADataChannelCountsEveryKlvRecordSkipped() throws Exception {
        assumeTrue(isLinux(), "live WebRTC loopback gated to Linux");
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            AtomicBoolean done = new AtomicBoolean();
            AtomicReference<Throwable> failure = new AtomicReference<>();
            Thread pusher = pushVideoAndKlv(m, done, failure);
            try {
                assertTrue(WebrtcProbe.nLoopbackViewerProbe(s.nativeHandleForTest(), "/cam",
                    false) > 0, "the viewer received no frame");
                // The session stays connected after the probe's viewer is gone, and every
                // record pushed meanwhile is skipped for it.
                Thread.sleep(300);
            } finally {
                done.set(true);
                pusher.join(5_000);
            }
            assertNull(failure.get(), () -> "push failed: " + failure.get());
            // A session's own counters are published at most 100 ms apart.
            long deadline = System.nanoTime() + 2_000_000_000L;
            SessionStats st = onlySession(m);
            long mountSkipped = m.stats().klvDcSkippedUnopened();
            while (st.klvDcSkippedUnopened() != mountSkipped && System.nanoTime() < deadline) {
                Thread.sleep(20);
                st = onlySession(m);
                mountSkipped = m.stats().klvDcSkippedUnopened();
            }
            assertFalse(st.dataChannelOpen(), st.toString());
            assertTrue(st.klvDcSkippedUnopened() > 0, st.toString());
            assertEquals(mountSkipped, st.klvDcSkippedUnopened(), st.toString());
        }
    }

    @Test @Timeout(60)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aViewerWithADataChannelCountsNoKlvRecordSkippedOnceItIsOpen() throws Exception {
        assumeTrue(isLinux(), "live WebRTC loopback gated to Linux");
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            AtomicBoolean done = new AtomicBoolean();
            AtomicReference<Throwable> failure = new AtomicReference<>();
            Thread pusher = pushVideoAndKlv(m, done, failure);
            long skipped;
            long mountSkipped;
            try {
                // It returns once its viewer got a record on the data channel, which the
                // server sends only on an open channel.
                assertTrue(WebrtcProbe.nLoopbackViewerProbe(s.nativeHandleForTest(), "/cam",
                    true) > 0, "the viewer received no frame");
                // The open channel is published at the end of the media thread's pass
                // that sent the record, so the listing can trail the viewer.
                long deadline = System.nanoTime() + 2_000_000_000L;
                SessionStats st = onlySession(m);
                while (!st.dataChannelOpen() && System.nanoTime() < deadline) {
                    Thread.sleep(10);
                    st = onlySession(m);
                }
                assertTrue(st.dataChannelOpen(), st.toString());
                skipped = st.klvDcSkippedUnopened();
                mountSkipped = m.stats().klvDcSkippedUnopened();
                Thread.sleep(300);
            } finally {
                done.set(true);
                pusher.join(5_000);
            }
            assertNull(failure.get(), () -> "push failed: " + failure.get());
            Thread.sleep(150); // past one refresh of the session's counters
            SessionStats st = onlySession(m);
            assertTrue(st.dataChannelOpen(), st.toString());
            assertEquals(skipped, st.klvDcSkippedUnopened(), st.toString());
            assertEquals(mountSkipped, m.stats().klvDcSkippedUnopened());
        }
    }

    @Test @Timeout(60)
    @EnabledIfSystemProperty(named = "tst.jniTestHooks", matches = "true")
    void aServerAtZeroViewersRefusesANewViewer() throws Exception {
        assumeTrue(isLinux(), "live WebRTC loopback gated to Linux");
        try (WhepServer s = WhepServer.bind("whep://127.0.0.1:0");
             MountHandle m = s.addMount("/cam", MountConfig.defaults())) {
            s.setMaxViewers(0);
            assertThrows(RuntimeException.class,
                () -> WebrtcProbe.nLoopbackViewerProbe(s.nativeHandleForTest(), "/cam", false));
            assertEquals(1L, s.stats().sessionsRejectedCap());
            assertTrue(m.sessions().isEmpty());
        }
    }
}
