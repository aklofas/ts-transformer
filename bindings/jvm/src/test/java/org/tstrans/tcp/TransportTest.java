package org.tstrans.tcp;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.tstrans.TestSupport.cancelNow;
import static org.tstrans.TestSupport.scaledMs;
import static org.tstrans.shells.ShellPeers.within;

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.net.Inet4Address;
import java.net.Inet6Address;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.nio.file.Path;
import java.security.KeyStore;
import java.security.cert.CertificateFactory;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLSocket;
import javax.net.ssl.TrustManagerFactory;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.tstrans.MuxException;
import org.tstrans.TcpException;
import org.tstrans.TestSupport;
import org.tstrans.mpegts.DemuxEvent;
import org.tstrans.mpegts.DemuxerConfig;
import org.tstrans.mpegts.Muxer;
import org.tstrans.mpegts.MuxerConfig;
import org.tstrans.mpegts.VideoCodec;
import org.tstrans.mpegts.DiscontinuityKind;
import org.tstrans.shells.CancelHandle;
import org.tstrans.shells.DemuxReceiver;
import org.tstrans.shells.MuxSender;
import org.tstrans.shells.OpenCancel;
import org.tstrans.shells.Receiver;
import org.tstrans.shells.Sender;
import org.tstrans.shells.ShellPeers.Cleanup;
import org.tstrans.shells.ShellPeers.Parked;
import org.tstrans.shells.ShellPeers.Watchdog;

@Timeout(90)
class TransportTest {

    private static final String LOOPBACK_V4 = "tcp://127.0.0.1:0?listen=1";
    private static final long PEER_WAIT_MS = 10_000;

    /** {@code n} TS packets on the null PID, packet {@code i} filled with {@code i}. */
    private static byte[] packets(int n) {
        byte[] out = new byte[n * 188];
        for (int i = 0; i < n; i++) {
            java.util.Arrays.fill(out, i * 188 + 4, (i + 1) * 188, (byte) i);
            out[i * 188] = 0x47;
            out[i * 188 + 1] = 0x1F;
            out[i * 188 + 2] = (byte) 0xFF;
            out[i * 188 + 3] = 0x10;
        }
        return out;
    }

    private static void assertKind(TcpException.Kind kind, Throwable e) {
        TcpException t = assertInstanceOf(TcpException.class, e);
        assertEquals(kind, t.kind(), t.getMessage());
    }

    private static Path resource(String name) throws Exception {
        return Path.of(TransportTest.class.getResource("/hls/" + name).toURI());
    }

    private static String tlsListenerUrl() throws Exception {
        return "tcps://127.0.0.1:0?listen=1&cert=" + resource("cert.pem") + "&key=" + resource("key.pem");
    }

    /** A client socket that trusts exactly the fixture certificate (SAN {@code 127.0.0.1}). */
    private static SSLSocket tlsClient(int port) throws Exception {
        KeyStore ks = KeyStore.getInstance(KeyStore.getDefaultType());
        ks.load(null, null);
        try (InputStream in = TransportTest.class.getResourceAsStream("/hls/cert.pem")) {
            ks.setCertificateEntry("tcp-test", CertificateFactory.getInstance("X.509").generateCertificate(in));
        }
        TrustManagerFactory tmf = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm());
        tmf.init(ks);
        SSLContext ctx = SSLContext.getInstance("TLS");
        ctx.init(null, tmf.getTrustManagers(), null);
        SSLSocket s = (SSLSocket) ctx.getSocketFactory().createSocket(InetAddress.getByName("127.0.0.1"), port);
        javax.net.ssl.SSLParameters p = s.getSSLParameters();
        p.setEndpointIdentificationAlgorithm("HTTPS");
        s.setSSLParameters(p);
        return s;
    }

    /** {@code accept()} bounded by a watchdog on the listener. */
    private static Transport accept(Listener l, Cleanup c) throws Exception {
        try (Watchdog w = new Watchdog(l.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
            return c.add(l.accept());
        }
    }

    private static java.net.Socket plainClient(Listener l, Cleanup c) throws Exception {
        return c.add(new java.net.Socket(InetAddress.getByName("127.0.0.1"), l.localPort()));
    }

    /** Write {@code bytes} on a daemon thread (a TLS write blocks until the server handshakes), then close. */
    private static CompletableFuture<Void> writeAndClose(java.net.Socket s, byte[] bytes) {
        CompletableFuture<Void> done = new CompletableFuture<>();
        Thread t = new Thread(() -> {
            try (s) {
                s.getOutputStream().write(bytes);
                s.getOutputStream().flush();
                done.complete(null);
            } catch (Throwable e) {
                done.completeExceptionally(e);
            }
        }, "tcp-client-write");
        t.setDaemon(true);
        t.start();
        return done;
    }

    /** Receive until {@code want} bytes arrived, bounded by a watchdog on the receiver. */
    private static byte[] recvUntil(Receiver rx, int want) throws Exception {
        ByteArrayOutputStream got = new ByteArrayOutputStream();
        try (Watchdog w = new Watchdog(rx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
            while (got.size() < want) got.write(rx.recvBytes());
        }
        return got.toByteArray();
    }

    @Test
    void anAcceptedConnectionReceivesTsAsAReceiver() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            java.net.Socket client = plainClient(l, c);
            Receiver rx = c.add(accept(l, c).intoReceiver());
            byte[] sent = packets(70);
            CompletableFuture<Void> written = writeAndClose(client, sent);
            ByteArrayOutputStream got = new ByteArrayOutputStream();
            TcpException end;
            try (Watchdog w = new Watchdog(rx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
                while (true) {
                    try {
                        got.write(rx.recvBytes());
                    } catch (TcpException e) {
                        end = e;
                        break;
                    }
                }
            }
            assertKind(TcpException.Kind.END_OF_STREAM, end);
            written.get(scaledMs(PEER_WAIT_MS), TimeUnit.MILLISECONDS);
            assertArrayEquals(sent, got.toByteArray());
            assertTrue(rx.localPort().isEmpty(), "an accepted connection reported a bound port");
        }
    }

    @Test
    void anAcceptedConnectionDemuxesAndCountsItsBytes() throws Exception {
        byte[] stream;
        try (Muxer m = new Muxer(TestSupport.roundtripConfig())) {
            for (int i = 0; i < 4; i++) m.pushVideo(TestSupport.syntheticH264Idr(), i * 3000L, true);
            stream = TestSupport.drain(m);
        }
        // A one-byte PES cap refuses every video PES of this stream: the config is applied only
        // if the Video events turn into PES_OVERSIZE discontinuities.
        DemuxerConfig config = DemuxerConfig.builder().pesCapPerPid(1).build();
        for (boolean withConfig : new boolean[] {false, true}) {
            try (Cleanup c = new Cleanup()) {
                Listener l = c.add(Listener.open(LOOPBACK_V4));
                java.net.Socket client = plainClient(l, c);
                Transport t = accept(l, c);
                DemuxReceiver rx = c.add(withConfig ? t.intoDemuxReceiver(config) : t.intoDemuxReceiver());
                CompletableFuture<Void> written = writeAndClose(client, stream);
                int maps = 0;
                int videos = 0;
                int oversize = 0;
                // The client's clean close ends the events with null.
                try (Watchdog w = new Watchdog(rx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
                    DemuxEvent e;
                    while ((e = rx.recvEvent()) != null) {
                        if (e instanceof DemuxEvent.ProgramMap) maps++;
                        if (e instanceof DemuxEvent.Video) videos++;
                        if (e instanceof DemuxEvent.Discontinuity d && d.kind() == DiscontinuityKind.PES_OVERSIZE) {
                            oversize++;
                        }
                    }
                }
                written.get(scaledMs(PEER_WAIT_MS), TimeUnit.MILLISECONDS);
                String what = "withConfig=" + withConfig + ": maps=" + maps + " videos=" + videos
                    + " oversize=" + oversize;
                assertTrue(maps >= 1, what);
                if (withConfig) {
                    assertTrue(videos == 0 && oversize >= 1, what);
                } else {
                    assertTrue(videos >= 1 && oversize == 0, what);
                }
                assertEquals(stream.length, rx.tsBytesDemuxed(), what);
            }
        }
    }

    @Test
    void anAcceptedConnectionSendsAsASender() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            java.net.Socket client = plainClient(l, c);
            Sender tx = c.add(accept(l, c).intoSender());
            byte[] sent = packets(7);
            tx.sendBytes(sent);
            tx.flush();
            client.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            assertArrayEquals(sent, client.getInputStream().readNBytes(sent.length));
            tx.close();
            assertEquals(-1, client.getInputStream().read(), "bytes beyond those sent");
        }
    }

    @Test
    void intoMuxSenderSendsAPatThePeerReads() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            java.net.Socket client = plainClient(l, c);
            Transport t = accept(l, c);
            MuxSender tx = c.add(t.intoMuxSender(TestSupport.roundtripConfig()));
            assertThrows(IllegalStateException.class, t::peerAddr, "the connection moved into the sender");
            assertTrue(tx.videoHandle().isPresent());
            tx.sendVideo(TestSupport.syntheticH264Idr(), 0L, true);
            tx.close();
            client.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            byte[] got = client.getInputStream().readAllBytes();
            assertTrue(got.length >= 188 && got.length % 188 == 0, "whole TS packets: " + got.length);
            assertEquals(0x47, got[0] & 0xFF, "sync byte");
            assertEquals(0, ((got[1] & 0x1F) << 8) | (got[2] & 0xFF), "the first packet is the PAT");
            assertEquals(0x40, got[1] & 0x40, "payload_unit_start_indicator");
        }
    }

    @Test
    void intoMuxSenderWithARefusedConfigLeavesTheTransportOpen() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            java.net.Socket client = plainClient(l, c);
            Transport t = accept(l, c);
            assertThrows(NullPointerException.class, () -> t.intoMuxSender(null));
            // Program number 0 is the NIT's: the muxer refuses it before the take.
            MuxerConfig refused = MuxerConfig.builder().programNumber(0)
                .addVideo(0x101, VideoCodec.H264).build();
            MuxException e = assertThrows(MuxException.class, () -> t.intoMuxSender(refused));
            assertEquals(MuxException.Kind.CONFIG_INVALID, e.kind());
            assertEquals(InetAddress.getByAddress(new byte[] {127, 0, 0, 1}), t.peerAddr().getAddress());
            Sender tx = c.add(t.intoSender());
            byte[] sent = packets(7);
            tx.sendBytes(sent);
            tx.flush();
            client.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            assertArrayEquals(sent, client.getInputStream().readNBytes(sent.length));
        }
    }

    @Test
    void intoMuxSenderWithANegativePsiIntervalOrBufferPacketsLeavesTheTransportOpen() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            java.net.Socket client = plainClient(l, c);
            Transport t = accept(l, c);
            MuxerConfig negativePsi = MuxerConfig.builder().addVideo(0x101, VideoCodec.H264)
                .psiIntervalMs(-1).build();
            MuxerConfig negativeBuffer = MuxerConfig.builder().addVideo(0x101, VideoCodec.H264)
                .bufferPackets(-1).build();
            for (MuxerConfig refused : List.of(negativePsi, negativeBuffer)) {
                MuxException e = assertThrows(MuxException.class, () -> t.intoMuxSender(refused));
                assertEquals(MuxException.Kind.CONFIG_INVALID, e.kind());
                assertEquals(InetAddress.getByAddress(new byte[] {127, 0, 0, 1}),
                    t.peerAddr().getAddress(), "the refused config took the connection");
            }
            Sender tx = c.add(t.intoSender());
            byte[] sent = packets(7);
            tx.sendBytes(sent);
            tx.flush();
            client.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            assertArrayEquals(sent, client.getInputStream().readNBytes(sent.length));
        }
    }

    @Test
    void aShellFromAnAcceptedConnectionOutlivesTheListener() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            java.net.Socket client = plainClient(l, c);
            Transport t = accept(l, c);
            l.close();
            Receiver rx = c.add(t.intoReceiver());
            byte[] sent = packets(8);
            // 1 504 bytes on loopback fit the socket buffer: this write cannot block the main thread.
            client.getOutputStream().write(sent);
            assertArrayEquals(sent, recvUntil(rx, sent.length));
        }
    }

    @Test
    void intoConsumesTheTransport() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            plainClient(l, c);
            Transport t = accept(l, c);
            // A null config is refused before the take: the transport stays usable.
            assertThrows(NullPointerException.class, () -> t.intoDemuxReceiver(null));
            assertEquals(InetAddress.getByAddress(new byte[] {127, 0, 0, 1}), t.peerAddr().getAddress());
            c.add(t.intoReceiver());
            assertThrows(IllegalStateException.class, t::peerAddr);
            assertThrows(IllegalStateException.class, t::intoSender);
            assertThrows(IllegalStateException.class,
                () -> t.intoMuxSender(TestSupport.roundtripConfig()));
            assertThrows(IllegalStateException.class, t::intoReceiver);
            assertThrows(IllegalStateException.class, t::intoDemuxReceiver);
            assertThrows(IllegalStateException.class,
                () -> t.intoDemuxReceiver(DemuxerConfig.builder().build()));
            t.close();
            t.close();
        }
    }

    @Test
    void theShellThrowsTcpExceptions() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(LOOPBACK_V4));
            plainClient(l, c);
            plainClient(l, c);
            Receiver rx = c.add(accept(l, c).intoReceiver());
            cancelNow(rx::cancelHandle);
            assertKind(TcpException.Kind.CLOSED, assertThrows(TcpException.class, rx::recvBytes));
            Sender tx = c.add(accept(l, c).intoSender());
            cancelNow(tx::cancelHandle);
            assertKind(TcpException.Kind.CLOSED,
                assertThrows(TcpException.class, () -> tx.sendBytes(packets(1))));
        }
    }

    @Test
    void aTlsListenerServesATlsClient() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(tlsListenerUrl()));
            SSLSocket client = c.add(tlsClient(l.localPort()));
            Receiver rx = c.add(accept(l, c).intoReceiver());
            byte[] sent = packets(70);
            CompletableFuture<Void> written = writeAndClose(client, sent);
            assertArrayEquals(sent, recvUntil(rx, sent.length));
            written.get(scaledMs(PEER_WAIT_MS), TimeUnit.MILLISECONDS);
        }
    }

    @Test
    void aTlsListenerWithoutACertificateIsInvalidConfig() {
        assertKind(TcpException.Kind.INVALID_CONFIG,
            assertThrows(TcpException.class, () -> Listener.open("tcps://127.0.0.1:0?listen=1")));
    }

    @Test
    void aPlainClientOnATlsListenerFailsTheFirstReceive() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(tlsListenerUrl()));
            java.net.Socket client = plainClient(l, c);
            Receiver rx = c.add(accept(l, c).intoReceiver());
            // Not a TLS record: the server's handshake must refuse it, not wait for more. The
            // failure surfaces through the receive path, which reports a dead transport.
            // One packet on loopback fits the socket buffer: this write cannot block the main thread.
            client.getOutputStream().write(packets(1));
            TcpException e;
            try (Watchdog w = new Watchdog(rx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
                e = assertThrows(TcpException.class, rx::recvBytes);
            }
            assertKind(TcpException.Kind.BROKEN, e);
            assertTrue(e.getMessage() != null && !e.getMessage().isEmpty(), "no message");
        }
    }

    @Test
    void aSenderToASilentTlsClientThrowsBackpressureAndCanRetry() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(tlsListenerUrl()));
            // A plain client that sends nothing: the server's handshake waits for its hello.
            plainClient(l, c);
            Sender tx = c.add(accept(l, c).intoSender());
            byte[] bundle = packets(7);
            try (Watchdog w = new Watchdog(tx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
                for (int attempt = 0; attempt < 2; attempt++) {
                    long t0 = System.nanoTime();
                    TcpException e = assertThrows(TcpException.class, () -> tx.sendBytes(bundle));
                    long ms = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
                    assertKind(TcpException.Kind.BACKPRESSURE, e);
                    assertTrue(ms < scaledMs(1000), "attempt " + attempt + ": threw after " + ms + " ms");
                }
                assertKind(TcpException.Kind.BACKPRESSURE, assertThrows(TcpException.class, tx::flush));
            }
            assertTrue(tx.isAlive(), "a handshake wait killed the sender");
        }
    }

    @Test
    void aSilentClientOnATlsListenerEndsWithTheCancel() throws Exception {
        for (boolean byClose : new boolean[] {false, true}) {
            try (Cleanup c = new Cleanup()) {
                Listener l = c.add(Listener.open(tlsListenerUrl()));
                // A plain client that sends nothing: the receive parks in the server's handshake.
                java.net.Socket client = plainClient(l, c);
                Receiver rx = c.add(accept(l, c).intoReceiver());
                // Closed before the receiver: if the cancel woke nothing, the client's EOF still
                // ends the handshake, so the test fails on its bound instead of hanging teardown.
                c.add(client);
                CancelHandle h = rx.cancelHandle(); // cancel-handle: the Parked watchdog closes it
                try (Parked p = new Parked(rx, h, "a silent client completed a TLS handshake", rx::recvBytes)) {
                    long t0 = System.nanoTime();
                    if (byClose) {
                        within(scaledMs(3000), "close()", () -> {
                            rx.close();
                            return null;
                        });
                    } else {
                        h.cancel();
                    }
                    Throwable end = p.awaitEnd(scaledMs(3000));
                    long ms = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
                    assertTrue(ms < scaledMs(3000), "byClose=" + byClose + ": ended after " + ms + " ms");
                    // A close that lands before the receive enters the native call makes it
                    // throw IllegalStateException; after a cancel the shell is still open, so a
                    // late entry reads the latched cancel and throws CLOSED too.
                    if (!(byClose && end instanceof IllegalStateException)) {
                        assertKind(TcpException.Kind.CLOSED, end);
                    }
                }
            }
        }
    }

    // ---- open: the caller gives the addresses to dial ----------------------

    /** A URL whose host no resolver answers: a connection that opens was not looked up. */
    private static String namedUrl(ServerSocket server) {
        return "tcp://relay.invalid:" + server.getLocalPort();
    }

    private static ServerSocket loopbackServer(Cleanup c) throws Exception {
        ServerSocket server = c.add(new ServerSocket(0, 2, InetAddress.getByName("127.0.0.1")));
        server.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
        return server;
    }

    private static List<InetAddress> loopback() throws Exception {
        return List.of(InetAddress.getByName("127.0.0.1"));
    }

    /** What {@code server} has accepted by now: nothing waits in its queue. */
    private static void assertNothingDialled(ServerSocket server) throws Exception {
        server.setSoTimeout(1);
        assertThrows(java.net.SocketTimeoutException.class, server::accept);
    }

    @Test
    void openDialsTheGivenAddressAndDoesNotResolveTheHost() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            Transport t = c.add(Transport.open(namedUrl(server), loopback()));
            assertEquals(server.getLocalSocketAddress(), t.peerAddr());
            java.net.Socket peer = c.add(server.accept());
            Sender tx = c.add(t.intoSender());
            byte[] sent = packets(7);
            tx.sendBytes(sent);
            tx.close();
            peer.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            assertArrayEquals(sent, peer.getInputStream().readAllBytes());
        }
    }

    /** The host's own address would answer; the dial ends at the list. */
    @Test
    void openDoesNotDialAHostThatResolvesAfterTheGivenAddressesFail() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            for (String host : new String[] {"127.0.0.1", "localhost"}) {
                String url = "tcp://" + host + ":" + server.getLocalPort();
                assertKind(TcpException.Kind.IO, assertThrows(TcpException.class,
                    () -> c.add(Transport.open(url, List.of(InetAddress.getByName("::1")))), host));
            }
            assertNothingDialled(server);
        }
    }

    /** The JDK hands out an IPv4-mapped address as an {@link Inet4Address}, except where the
     * caller builds the {@link Inet6Address} itself; that one is dialled over IPv4 too. */
    @Test
    void openDialsAnIpv4MappedAddressOverIpv4() throws Exception {
        byte[] mapped = new byte[16];
        mapped[10] = mapped[11] = (byte) 0xFF;
        mapped[12] = 127;
        mapped[15] = 1;
        assertInstanceOf(Inet4Address.class, InetAddress.getByAddress(mapped));
        InetAddress kept = Inet6Address.getByAddress(null, mapped, 0);
        assertInstanceOf(Inet6Address.class, kept);
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            Transport t = c.add(Transport.open(namedUrl(server), List.of(kept)));
            assertInstanceOf(Inet4Address.class, t.peerAddr().getAddress());
        }
    }

    @Test
    void openKeepsTheUrlsHostAsTheTlsName() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Listener l = c.add(Listener.open(tlsListenerUrl()));
            // The certificate names 127.0.0.1, the address dialled, and not the URL's host.
            String url = "tcps://relay.invalid:" + l.localPort() + "?ca=" + resource("cert.pem");
            CompletableFuture<Void> served = new CompletableFuture<>();
            Thread server = new Thread(() -> {
                try (Receiver rx = accept(l, c).intoReceiver();
                     Watchdog w = new Watchdog(rx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
                    rx.recvBytes();
                    served.completeExceptionally(new AssertionError("the handshake completed"));
                } catch (TcpException refused) {
                    served.complete(null);
                } catch (Throwable e) {
                    served.completeExceptionally(e);
                }
            }, "tls-server");
            server.setDaemon(true);
            server.start();
            assertKind(TcpException.Kind.TLS,
                assertThrows(TcpException.class, () -> Transport.open(url, loopback())));
            served.get(scaledMs(PEER_WAIT_MS) * 2, TimeUnit.MILLISECONDS);
        }
    }

    /** The other half: a certificate that names the URL's host, and not the address dialled,
     * is accepted. */
    @Test
    void openAcceptsACertificateForTheUrlsHost() throws Exception {
        try (Cleanup c = new Cleanup()) {
            Path cert = resource("relay-cert.pem");
            Listener l = c.add(Listener.open("tcps://127.0.0.1:0?listen=1&cert=" + cert
                + "&key=" + resource("relay-key.pem")));
            String url = "tcps://relay.invalid:" + l.localPort() + "?ca=" + cert;
            byte[] sent = packets(7);
            CompletableFuture<Integer> read = new CompletableFuture<>();
            Thread server = new Thread(() -> {
                try (Receiver rx = accept(l, c).intoReceiver();
                     Watchdog w = new Watchdog(rx.cancelHandle(), scaledMs(PEER_WAIT_MS))) {
                    read.complete(rx.recvBytes().length);
                } catch (Throwable e) {
                    read.completeExceptionally(e);
                }
            }, "tls-server");
            server.setDaemon(true);
            server.start();
            Sender tx = c.add(Transport.open(url, loopback()).intoSender());
            tx.sendBytes(sent);
            tx.close();
            assertTrue(read.get(scaledMs(PEER_WAIT_MS) * 2, TimeUnit.MILLISECONDS) > 0);
        }
    }

    /** A TLS 1.2 server holding the fixture certificate. TLS 1.2 sends nothing after its
     * handshake, so a client that only closes has no unread bytes that would turn its close
     * into a reset. */
    private static javax.net.ssl.SSLEngine tlsServerEngine() throws Exception {
        java.security.cert.Certificate cert;
        try (InputStream in = TransportTest.class.getResourceAsStream("/hls/cert.pem")) {
            cert = CertificateFactory.getInstance("X.509").generateCertificate(in);
        }
        String pem = java.nio.file.Files.readString(resource("key.pem"));
        byte[] der = java.util.Base64.getMimeDecoder().decode(pem.replaceAll("-----[A-Z ]+-----", ""));
        java.security.PrivateKey key = java.security.KeyFactory.getInstance(cert.getPublicKey().getAlgorithm())
            .generatePrivate(new java.security.spec.PKCS8EncodedKeySpec(der));
        KeyStore ks = KeyStore.getInstance(KeyStore.getDefaultType());
        ks.load(null, null);
        ks.setKeyEntry("tcp-test", key, new char[0], new java.security.cert.Certificate[] {cert});
        javax.net.ssl.KeyManagerFactory kmf =
            javax.net.ssl.KeyManagerFactory.getInstance(javax.net.ssl.KeyManagerFactory.getDefaultAlgorithm());
        kmf.init(ks, new char[0]);
        SSLContext ctx = SSLContext.getInstance("TLS");
        ctx.init(kmf.getKeyManagers(), null, null);
        javax.net.ssl.SSLEngine engine = ctx.createSSLEngine();
        engine.setUseClientMode(false);
        engine.setEnabledProtocols(new String[] {"TLSv1.2"});
        return engine;
    }

    /** Serve {@code s} to its end: handshake, complete {@code handshaken}, wait for
     * {@code mayRead}, then read on. True when the peer's {@code close_notify} arrived
     * before the stream ended; an {@code SSLSocket} would not tell the two ends apart. */
    private static boolean endsWithCloseNotify(java.net.Socket s, javax.net.ssl.SSLEngine engine,
            CompletableFuture<Void> handshaken, CompletableFuture<Void> mayRead) throws Exception {
        s.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
        InputStream in = s.getInputStream();
        java.io.OutputStream out = s.getOutputStream();
        java.nio.ByteBuffer netIn = java.nio.ByteBuffer.allocate(engine.getSession().getPacketBufferSize());
        netIn.limit(0);
        java.nio.ByteBuffer netOut = java.nio.ByteBuffer.allocate(engine.getSession().getPacketBufferSize());
        java.nio.ByteBuffer app = java.nio.ByteBuffer.allocate(engine.getSession().getApplicationBufferSize());
        engine.beginHandshake();
        while (true) {
            switch (engine.getHandshakeStatus()) {
                case NEED_TASK -> {
                    for (Runnable task = engine.getDelegatedTask(); task != null; task = engine.getDelegatedTask()) {
                        task.run();
                    }
                    continue;
                }
                case NEED_WRAP -> {
                    netOut.clear();
                    engine.wrap(java.nio.ByteBuffer.allocate(0), netOut);
                    out.write(netOut.array(), 0, netOut.position());
                    out.flush();
                    continue;
                }
                case NEED_UNWRAP -> { }
                default -> {
                    if (!handshaken.isDone()) {
                        handshaken.complete(null);
                        mayRead.get(scaledMs(PEER_WAIT_MS), TimeUnit.MILLISECONDS);
                    }
                }
            }
            app.clear();
            javax.net.ssl.SSLEngineResult r = engine.unwrap(netIn, app);
            if (engine.isInboundDone()) {
                return true;
            }
            if (r.getStatus() == javax.net.ssl.SSLEngineResult.Status.BUFFER_UNDERFLOW) {
                netIn.compact();
                int n = in.read(netIn.array(), netIn.position(), netIn.remaining());
                if (n < 0) {
                    return false;
                }
                netIn.position(netIn.position() + n);
                netIn.flip();
            }
        }
    }

    @Test
    void closingATlsConnectionThatWasNeverConvertedSendsTheCloseNotify() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            String url = "tcps://127.0.0.1:" + server.getLocalPort() + "?ca=" + resource("cert.pem");
            CompletableFuture<Void> handshaken = new CompletableFuture<>();
            CompletableFuture<Void> closed = new CompletableFuture<>();
            CompletableFuture<Boolean> notified = new CompletableFuture<>();
            Thread peer = new Thread(() -> {
                try (java.net.Socket s = server.accept()) {
                    notified.complete(endsWithCloseNotify(s, tlsServerEngine(), handshaken, closed));
                } catch (Throwable e) {
                    handshaken.completeExceptionally(e);
                    notified.completeExceptionally(e);
                }
            }, "tls-server");
            peer.setDaemon(true);
            peer.start();
            Transport t = Transport.open(url, loopback());
            handshaken.get(scaledMs(PEER_WAIT_MS), TimeUnit.MILLISECONDS);
            // The peer reads nothing until the close has returned: the close does not wait for it.
            t.close();
            closed.complete(null);
            assertTrue(notified.get(scaledMs(PEER_WAIT_MS) * 2, TimeUnit.MILLISECONDS),
                "the stream ended without a close_notify");
        }
    }

    @Test
    void closingAConvertedTransportLeavesItsShellOpen() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            Transport t = Transport.open("tcp://127.0.0.1:" + server.getLocalPort(), loopback());
            java.net.Socket peer = c.add(server.accept());
            Sender tx = c.add(t.intoSender());
            t.close();
            byte[] sent = packets(7);
            tx.sendBytes(sent);
            tx.flush();
            peer.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            assertArrayEquals(sent, peer.getInputStream().readNBytes(sent.length));
        }
    }

    @Test
    void openRefusesAddressesItWouldNotDial() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            String url = namedUrl(server);
            assertThrows(NullPointerException.class, () -> Transport.open(url, null));
            assertThrows(NullPointerException.class,
                () -> Transport.open(url, Arrays.asList(InetAddress.getByName("127.0.0.1"), null)));
            IllegalArgumentException empty = assertThrows(IllegalArgumentException.class,
                () -> Transport.open(url, List.of()));
            assertTrue(empty.getMessage().contains("empty"), empty.getMessage());
            for (String text : new String[] {"0.0.0.0", "::", "224.0.0.1", "ff02::1", "255.255.255.255"}) {
                List<InetAddress> addrs = List.of(InetAddress.getByName("127.0.0.1"), InetAddress.getByName(text));
                IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                    () -> Transport.open(url, addrs), text);
                assertTrue(e.getMessage().contains("names no single host"), e.getMessage());
            }
            byte[] linkLocal = InetAddress.getByName("fe80::1").getAddress();
            List<InetAddress> scoped = List.of(Inet6Address.getByAddress(null, linkLocal, 2));
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> Transport.open(url, scoped));
            assertTrue(e.getMessage().contains("scope"), e.getMessage());
            assertNothingDialled(server);
        }
    }

    /** The URL's {@code end_timeout} goes with a list of addresses: the dial uses both. */
    @Test
    void openTakesAnEndTimeoutWithTheGivenAddresses() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            for (int seconds : new int[] {1, 7, 60}) {
                String url = namedUrl(server) + "?end_timeout=" + seconds;
                Transport t = c.add(Transport.open(url, loopback()));
                assertEquals(server.getLocalSocketAddress(), t.peerAddr(), url);
                java.net.Socket peer = c.add(server.accept());
                Sender tx = c.add(t.intoSender());
                byte[] sent = packets(7);
                tx.sendBytes(sent);
                tx.finish();
                peer.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
                assertArrayEquals(sent, peer.getInputStream().readAllBytes(), url);
            }
        }
    }

    @Test
    void openNamesAnEndTimeoutItRefusesAndDialsNothing() throws Exception {
        try (Cleanup c = new Cleanup()) {
            ServerSocket server = loopbackServer(c);
            for (String value : new String[] {"0", "61", "-1", "1.5", "soon", ""}) {
                String url = namedUrl(server) + "?end_timeout=" + value;
                TcpException e = assertThrows(TcpException.class,
                    () -> c.add(Transport.open(url, loopback())), url);
                assertKind(TcpException.Kind.URL, e);
                assertTrue(e.getMessage().contains("end_timeout"), e.getMessage());
            }
            assertNothingDialled(server);
        }
    }

    /** The order of the checks: the scheme, the cancelled object, the addresses, the URL. */
    @Test
    void openChecksTheSchemeThenTheCancelThenTheAddressesThenTheUrl() throws Exception {
        try (Cleanup c = new Cleanup(); OpenCancel cancelled = new OpenCancel();
             OpenCancel live = new OpenCancel()) {
            ServerSocket server = loopbackServer(c);
            String url = namedUrl(server);
            cancelled.cancel();
            for (String other : new String[] {"srt://127.0.0.1:1", "udp://127.0.0.1:1", "nope"}) {
                IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                    () -> Transport.open(other, List.of(), cancelled), other);
                assertTrue(e.getMessage().contains("expected one of: tcp, tcps"), e.getMessage());
            }
            assertKind(TcpException.Kind.CLOSED, assertThrows(TcpException.class,
                () -> Transport.open(url, List.of(), cancelled)));
            assertKind(TcpException.Kind.CLOSED, assertThrows(TcpException.class,
                () -> Transport.open(url, loopback(), cancelled)));
            assertThrows(IllegalArgumentException.class,
                () -> Transport.open("tcp://relay.invalid:x", List.of(), live));
            assertKind(TcpException.Kind.URL, assertThrows(TcpException.class,
                () -> Transport.open("tcp://relay.invalid:x", loopback(), live)));
            assertKind(TcpException.Kind.URL, assertThrows(TcpException.class,
                () -> Transport.open("tcp://127.0.0.1:0?listen=1", loopback(), live)));
            OpenCancel closed = new OpenCancel();
            closed.close();
            assertThrows(IllegalStateException.class, () -> Transport.open(url, loopback(), closed));
            assertNothingDialled(server);

            c.add(Transport.open(url, loopback(), live));
            // The open has returned: the object no longer reaches the connection.
            live.cancel();
            server.setSoTimeout((int) scaledMs(PEER_WAIT_MS));
            c.add(server.accept());
        }
    }
}
