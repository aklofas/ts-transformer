package org.tstrans.rtp;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assumptions.assumeTrue;
import static org.tstrans.TestSupport.isLinux;
import static org.tstrans.TestSupport.roundtripConfig;
import static org.tstrans.TestSupport.scaledMs;
import static org.tstrans.TestSupport.syntheticH264Idr;
import static org.tstrans.TestSupport.waitUntil;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.DatagramPacket;
import java.net.DatagramSocket;
import java.net.Inet6Address;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.OptionalInt;
import java.util.OptionalLong;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.function.Function;
import java.util.stream.Collectors;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.EnumSource;
import org.junit.jupiter.params.provider.ValueSource;
import org.tstrans.RtspException;
import org.tstrans.mpegts.Muxer;
import org.tstrans.shells.CancelHandle;
import org.tstrans.shells.DemuxReceiver;

/**
 * {@link RtspClientConfig#mediaSource()}, the UDP port range, the send buffer and the addresses
 * to dial: the values read back, a range
 * that holds no pair is refused at {@code build()}, and both reach the client. A scripted RTSP
 * server on 127.0.0.1 sets up a UDP session and then sends its media from 127.0.0.2, which the
 * default setting turns away and {@link MediaSource#any()} takes; the SETUP's
 * {@code client_port=} lies in the range; a {@code source=} host name in the SETUP reply that
 * does not resolve is ignored; a client given its address reaches a server whose URL host does
 * not resolve.
 *
 * <p>The tests that send from 127.0.0.2 run on Linux, which routes every 127.0.0.0/8 address to
 * the loopback; elsewhere they are skipped.
 */
class RtspClientSettingsTest {
    private static final String URL = "rtsp://127.0.0.1:554/live";
    private static final String SDP =
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=settings\r\nt=0 0\r\n"
            + "a=control:*\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

    @Test
    void mediaSourceRoundTrips() throws Exception {
        assertEquals(MediaSource.setupReply(), RtspClientConfig.of(URL).mediaSource());
        assertEquals(MediaSource.any(),
            RtspClientConfig.builder(URL).mediaSource(MediaSource.any()).build().mediaSource());
        InetAddress second = InetAddress.getByName("127.0.0.2");
        MediaSource ip = RtspClientConfig.builder(URL).mediaSource(MediaSource.ip(second)).build()
            .mediaSource();
        assertEquals(MediaSource.ip(second), ip);
        assertEquals(second, ip.address().orElseThrow());
        assertTrue(MediaSource.any().address().isEmpty());
        assertTrue(MediaSource.setupReply().address().isEmpty());
        assertNotEquals(MediaSource.any(), MediaSource.setupReply());
        assertEquals(MediaSource.ip(second).hashCode(), MediaSource.ip(InetAddress.getByName("127.0.0.2")).hashCode());
        assertTrue(RtspClientConfig.builder(URL).mediaSource(MediaSource.ip(second)).build().toString()
            .contains("mediaSource=ip(127.0.0.2)"));
        assertTrue(RtspClientConfig.of(URL).toString().contains("mediaSource=setupReply"));
    }

    @Test
    void aNullMediaSourceIsRefused() {
        assertThrows(NullPointerException.class, () -> RtspClientConfig.builder(URL).mediaSource(null));
        assertThrows(NullPointerException.class, () -> MediaSource.ip(null));
    }

    /** An address no datagram can come from (unspecified, multicast, broadcast, also written
     * IPv4-mapped) is refused where it is set, by the rule the client's connect refuses it by. */
    @Test
    void anAddressNoDatagramCanComeFromIsRefused() throws Exception {
        String[] refused = {"0.0.0.0", "::", "239.1.1.1", "ff15::1", "255.255.255.255",
            "::ffff:255.255.255.255", "::ffff:0.0.0.0"};
        for (String text : refused) {
            MediaSource source = MediaSource.ip(InetAddress.getByName(text));
            RtspClientConfig.Builder b = RtspClientConfig.builder(URL);
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> b.mediaSource(source), text);
            assertTrue(e.getMessage().contains("no datagram can come from"), e.getMessage());
        }
        for (String text : new String[] {"127.0.0.2", "::1", "10.0.0.5"}) {
            InetAddress address = InetAddress.getByName(text);
            assertEquals(address, RtspClientConfig.builder(URL).mediaSource(MediaSource.ip(address))
                .build().mediaSource().address().orElseThrow(), text);
        }
    }

    @Test
    void udpPortRangeRoundTrips() {
        RtspClientConfig unset = RtspClientConfig.of(URL);
        assertEquals(OptionalInt.empty(), unset.udpPortRangeLow());
        assertEquals(OptionalInt.empty(), unset.udpPortRangeHigh());
        RtspClientConfig set = RtspClientConfig.builder(URL).udpPortRange(5004, 5019).build();
        assertEquals(OptionalInt.of(5004), set.udpPortRangeLow());
        assertEquals(OptionalInt.of(5019), set.udpPortRangeHigh());
        // 5006 and 5007 are the one pair of the range.
        assertEquals(OptionalInt.of(5005),
            RtspClientConfig.builder(URL).udpPortRange(5005, 5007).build().udpPortRangeLow());
        assertTrue(set.toString().contains("udpPortRange=5004-5019"), set.toString());
        assertTrue(unset.toString().contains("udpPortRange=None"), unset.toString());
    }

    @Test
    void sndbufRoundTrips() {
        RtspClientConfig unset = RtspClientConfig.of(URL);
        assertEquals(OptionalInt.empty(), unset.sndbuf());
        RtspClientConfig set = RtspClientConfig.builder(URL).sndbuf(262144).build();
        assertEquals(OptionalInt.of(262144), set.sndbuf());
        assertTrue(set.toString().contains("sndbuf=262144"), set.toString());
        assertTrue(unset.toString().contains("sndbuf=None"), unset.toString());
        int largest = 256 * 1024 * 1024;
        assertEquals(OptionalInt.of(largest), RtspClientConfig.builder(URL).sndbuf(largest).build().sndbuf());
    }

    @Test
    void aBadSndbufIsRefused() {
        for (int bytes : new int[] {0, -1, 256 * 1024 * 1024 + 1}) {
            RtspClientConfig.Builder b = RtspClientConfig.builder(URL).sndbuf(bytes);
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class, b::build,
                Integer.toString(bytes));
            assertTrue(e.getMessage().contains("sndbuf") && e.getMessage().contains(Integer.toString(bytes)),
                e.getMessage());
        }
    }

    @Test
    void connectToRoundTrips() throws Exception {
        assertEquals(Optional.empty(), RtspClientConfig.of(URL).connectTo());
        assertTrue(RtspClientConfig.of(URL).toString().contains("connectTo=None"));
        List<InetAddress> given = new ArrayList<>(
            List.of(InetAddress.getByName("10.0.0.5"), InetAddress.getByName("::1")));
        List<InetAddress> expected = List.copyOf(given);
        String url = "rtsp://cam:hunter2@cam.example:554/live";
        RtspClientConfig set = RtspClientConfig.builder(url).connectTo(given).build();
        given.clear();
        assertEquals(expected, set.connectTo().orElseThrow(), "the list is copied");
        assertThrows(UnsupportedOperationException.class, () -> set.connectTo().orElseThrow().clear());
        String text = set.toString();
        assertTrue(text.contains("connectTo=[10.0.0.5, 0:0:0:0:0:0:0:1]"), text);
        assertFalse(text.contains("hunter2"), text);
    }

    @Test
    void addressesTheClientWouldNotDialAreRefused() throws Exception {
        RtspClientConfig.Builder b = RtspClientConfig.builder(URL);
        assertThrows(NullPointerException.class, () -> b.connectTo(null));
        assertThrows(NullPointerException.class, () -> b.connectTo(Arrays.asList((InetAddress) null)));
        assertThrows(IllegalArgumentException.class, () -> b.connectTo(List.of()));
        for (String text : new String[] {"0.0.0.0", "::", "239.1.1.1", "ff15::1", "255.255.255.255"}) {
            List<InetAddress> addrs = List.of(InetAddress.getByName("10.0.0.5"), InetAddress.getByName(text));
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class,
                () -> b.connectTo(addrs), text);
            assertTrue(e.getMessage().contains("names no single host"), e.getMessage());
        }
        byte[] linkLocal = InetAddress.getByName("fe80::1").getAddress();
        List<InetAddress> scoped = List.of(Inet6Address.getByAddress(null, linkLocal, 2));
        IllegalArgumentException e = assertThrows(IllegalArgumentException.class, () -> b.connectTo(scoped));
        assertTrue(e.getMessage().contains("scope"), e.getMessage());
        assertEquals(Optional.empty(), b.build().connectTo(), "a refused list is not kept");
    }

    /** {@code camera.invalid} resolves nowhere, so the session proves the name was not looked
     * up. */
    @Test
    @Timeout(30)
    void aGivenAddressIsDialledAndTheUrlsHostStaysInTheRequest() throws Exception {
        List<InetAddress> loopback = List.of(InetAddress.getByName("127.0.0.1"));
        try (UdpSessionServer server = new UdpSessionServer("", "127.0.0.1")) {
            String url = server.udpConfig().build().url().replace("127.0.0.1", "camera.invalid");
            RtspClientConfig config = RtspClientConfig.builder(url).transportPref(TransportPref.UDP)
                .keepalive(false).connectTo(loopback).build();
            try (RtspSession session = RtspClient.connect(config)) {
                assertFalse(session.isTornDown());
            }
            assertTrue(server.requests.get(0).startsWith("OPTIONS " + url + " "), server.requests.get(0));
        }
    }

    /** Every call that dials an RTSP server from a config. */
    private enum Dial {
        CONNECT(RtspClient::connect),
        CONNECT_H264(RtspClient::connectH264),
        PUSH(config -> RtspClient.push(config, PushDescription.mp2t()));

        interface Call { AutoCloseable dial(RtspClientConfig config) throws Exception; }

        final Call call;

        Dial(Call call) { this.call = call; }
    }

    /** The server hangs up on the first request, which names the URL's host;
     * {@code camera.invalid} resolves nowhere. */
    @ParameterizedTest
    @EnumSource(Dial.class)
    @Timeout(30)
    void everyDialTakesTheGivenAddress(Dial dial) throws Exception {
        InetAddress loopback = InetAddress.getByName("127.0.0.1");
        try (ServerSocket server = new ServerSocket(0, 1, loopback)) {
            server.setSoTimeout((int) scaledMs(10_000));
            String url = "rtsp://camera.invalid:" + server.getLocalPort() + "/live";
            CompletableFuture<String> first = new CompletableFuture<>();
            Thread peer = new Thread(() -> {
                try (Socket s = server.accept()) {
                    s.setSoTimeout((int) scaledMs(10_000));
                    first.complete(new BufferedReader(new InputStreamReader(
                        s.getInputStream(), StandardCharsets.US_ASCII)).readLine());
                } catch (Throwable e) {
                    first.completeExceptionally(e);
                }
            }, "hang-up-server");
            peer.setDaemon(true);
            peer.start();
            RtspClientConfig config = RtspClientConfig.builder(url).keepalive(false)
                .connectTo(List.of(loopback)).build();
            assertThrows(RtspException.class, () -> dial.call.dial(config).close());
            assertEquals(url, first.get(scaledMs(10_000), TimeUnit.MILLISECONDS).split(" ")[1]);
        }
    }

    /** The host's own address would answer; the dial ends at the list. */
    @ParameterizedTest
    @EnumSource(Dial.class)
    @Timeout(30)
    void aHostThatResolvesIsNotDialledAfterTheGivenAddressesFail(Dial dial) throws Exception {
        try (ServerSocket server = new ServerSocket(0, 2, InetAddress.getByName("127.0.0.1"))) {
            for (String host : new String[] {"127.0.0.1", "localhost"}) {
                RtspClientConfig config = RtspClientConfig
                    .builder("rtsp://" + host + ":" + server.getLocalPort() + "/live")
                    .keepalive(false).requestTimeoutMs(2_000)
                    .connectTo(List.of(InetAddress.getByName("::1"))).build();
                RtspException e = assertThrows(RtspException.class,
                    () -> dial.call.dial(config).close(), host);
                assertEquals(RtspException.Kind.IO, e.kind(), e.getMessage());
            }
            server.setSoTimeout(1);
            assertThrows(java.net.SocketTimeoutException.class, server::accept);
        }
    }

    @Test
    void undeliveredTimeoutMsRoundTrips() {
        RtspClientConfig unset = RtspClientConfig.of(URL);
        assertEquals(OptionalLong.empty(), unset.undeliveredTimeoutMs());
        assertTrue(unset.toString().contains("undeliveredTimeoutMs=None"), unset.toString());
        for (long ms : new long[] {1_000, 60_000}) {
            RtspClientConfig set = RtspClientConfig.builder(URL).undeliveredTimeoutMs(ms).build();
            assertEquals(OptionalLong.of(ms), set.undeliveredTimeoutMs());
            assertTrue(set.toString().contains("undeliveredTimeoutMs=" + ms), set.toString());
        }
    }

    @Test
    void anUndeliveredTimeoutOutsideItsRangeIsRefused() {
        for (long ms : new long[] {0, -1, 999, 60_001, Long.MAX_VALUE}) {
            RtspClientConfig.Builder b = RtspClientConfig.builder(URL).undeliveredTimeoutMs(ms);
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class, b::build,
                Long.toString(ms));
            assertTrue(e.getMessage().contains("undeliveredTimeoutMs")
                && e.getMessage().contains(Long.toString(ms)), e.getMessage());
        }
    }

    @Test
    void aBadPortRangeIsRefused() {
        int[][] refused = {{0, 10}, {10, 5}, {5005, 5006}, {5004, 5004}, {65534, 65536}, {-1, 10},
            {65535, 65535}};
        for (int[] r : refused) {
            RtspClientConfig.Builder b = RtspClientConfig.builder(URL).udpPortRange(r[0], r[1]);
            IllegalArgumentException e = assertThrows(IllegalArgumentException.class, b::build,
                Arrays.toString(r));
            assertTrue(e.getMessage().contains("udpPortRange"), e.getMessage());
        }
    }

    /** These codes are package-private, so their pin to the native decode table lives here
     * (native table: rtp/client.rs). */
    @Test
    void codesMatchTheNativeDecodeTable() throws Exception {
        assertEquals(Map.of("AUTO", 0, "UDP", 1, "TCP", 2), codes(TransportPref.values(), TransportPref::code));
        assertEquals(Map.of("V1_0", 0, "V2_0", 1), codes(RtspVersion.values(), RtspVersion::code));
        assertEquals(0, MediaSource.setupReply().code());
        assertEquals(1, MediaSource.ip(InetAddress.getByName("10.0.0.5")).code());
        assertEquals(2, MediaSource.any().code());
    }

    private static <E extends Enum<E>> Map<String, Integer> codes(E[] values, Function<E, Integer> code) {
        return Arrays.stream(values).collect(Collectors.toMap(Enum::name, code));
    }

    // ---- The values reach the client: a scripted server ----

    @ParameterizedTest(name = "{0}")
    @ValueSource(strings = {"default", "setupReply", "any", "ip"})
    @Timeout(30)
    void mediaFromAnotherAddressIsTakenOnlyWhenTheSettingAllowsIt(String which) throws Exception {
        assumeTrue(isLinux(), "sends from 127.0.0.2, which only Linux routes to the loopback");
        boolean delivered = which.equals("any") || which.equals("ip");
        try (UdpSessionServer server = new UdpSessionServer("", "127.0.0.2")) {
            RtspClientConfig.Builder b = server.udpConfig();
            switch (which) {
                case "setupReply" -> b.mediaSource(MediaSource.setupReply());
                case "any" -> b.mediaSource(MediaSource.any());
                case "ip" -> b.mediaSource(MediaSource.ip(InetAddress.getByName("127.0.0.2")));
                default -> { }
            }
            try (RtspSession session = RtspClient.connect(b.build());
                 DemuxReceiver rx = session.intoDemuxReceiver();
                 CancelHandle cancel = rx.cancelHandle()) {
                CountDownLatch seen = new CountDownLatch(1);
                Thread consumer = new Thread(() -> {
                    try {
                        rx.recvEvent();
                        seen.countDown();
                    } catch (Exception ignored) {
                        // the cancel at the test's end
                    }
                }, "settings-consumer");
                consumer.setDaemon(true);
                consumer.start();
                try {
                    waitUntil(() -> seen.getCount() == 0 || rejected(rx) >= 3, scaledMs(10_000));
                    if (delivered) {
                        assertEquals(0, seen.getCount(), "no event from 127.0.0.2: " + rx.rtpStats());
                        assertEquals(0, rejected(rx), rx.rtpStats().toString());
                    } else {
                        assertTrue(rejected(rx) >= 3, rx.rtpStats().toString());
                        assertEquals(1, seen.getCount(), "an event from 127.0.0.2 was handed out");
                    }
                } finally {
                    cancel.cancel();
                    consumer.join(10_000);
                }
            }
        }
    }

    private static long rejected(DemuxReceiver rx) {
        return rx.rtpStats().orElseThrow().sourceRejected();
    }

    /** {@code source=media.invalid} (RFC 2606's reserved name) cannot resolve: the name is
     * ignored, the connect succeeds and the session takes media from the RTSP server's address
     * alone, so what 127.0.0.2 sends is turned away. */
    @Test
    @Timeout(30)
    void anUnresolvableSourceHostIsIgnoredAndTheServersAddressPinned() throws Exception {
        assumeTrue(isLinux(), "the scripted server's media socket binds 127.0.0.2");
        try (UdpSessionServer server = new UdpSessionServer(";source=media.invalid", "127.0.0.2");
             RtspSession session = RtspClient.connect(server.udpConfig().build());
             DemuxReceiver rx = session.intoDemuxReceiver();
             CancelHandle cancel = rx.cancelHandle()) {
            CountDownLatch seen = new CountDownLatch(1);
            Thread consumer = new Thread(() -> {
                try {
                    rx.recvEvent();
                    seen.countDown();
                } catch (Exception ignored) {
                    // the cancel at the test's end
                }
            }, "settings-consumer");
            consumer.setDaemon(true);
            consumer.start();
            try {
                waitUntil(() -> seen.getCount() == 0 || rejected(rx) >= 3, scaledMs(10_000));
                assertTrue(rejected(rx) >= 3, rx.rtpStats().toString());
                assertEquals(1, seen.getCount(), "an event from 127.0.0.2 was handed out");
            } finally {
                cancel.cancel();
                consumer.join(10_000);
            }
        }
    }

    @Test
    @Timeout(30)
    void theUdpPortRangeReachesTheSetup() throws Exception {
        // Below the kernel's ephemeral ports, so a port the operating system picked never
        // lands in the range.
        int lo = 21100;
        int hi = 21131;
        try (UdpSessionServer server = new UdpSessionServer("", "127.0.0.1")) {
            try (RtspSession session = RtspClient.connect(server.udpConfig().udpPortRange(lo, hi).build())) {
                assertFalse(session.isTornDown());
            }
            String transport = RawRtspPeer.header(server.setup(), "Transport");
            String ports = transport.substring(transport.indexOf("client_port=") + "client_port=".length())
                .split(";", 2)[0];
            int rtp = Integer.parseInt(ports.split("-")[0]);
            int rtcp = Integer.parseInt(ports.split("-")[1]);
            assertTrue(lo <= rtp && rtcp <= hi && rtp % 2 == 0 && rtcp == rtp + 1, transport);
        }
    }

    /** RTP/MP2T datagrams (payload type 33) of 24 muxed IDRs, seven TS packets each. */
    private static List<byte[]> tsDatagrams() throws Exception {
        ByteArrayOutputStream ts = new ByteArrayOutputStream();
        byte[] buf = new byte[8192];
        try (Muxer m = new Muxer(roundtripConfig())) {
            for (int i = 0; i < 24; i++) m.pushVideo(syntheticH264Idr(), i * 3000L, true);
            int n;
            while ((n = m.pull(buf)) > 0) ts.write(buf, 0, n);
        }
        byte[] all = ts.toByteArray();
        List<byte[]> out = new ArrayList<>();
        for (int off = 0, seq = 0; off < all.length; off += 7 * 188, seq++) {
            int len = Math.min(7 * 188, all.length - off);
            byte[] d = new byte[12 + len];
            d[0] = (byte) 0x80;
            d[1] = 33;
            d[2] = (byte) (seq >> 8);
            d[3] = (byte) seq;
            long rtpTs = seq * 3000L;
            for (int i = 0; i < 4; i++) d[4 + i] = (byte) (rtpTs >> (24 - 8 * i));
            for (int i = 0; i < 4; i++) d[8 + i] = (byte) (0x5E771 >> (24 - 8 * i));
            System.arraycopy(all, off, d, 12, len);
            out.add(d);
        }
        return out;
    }

    /**
     * A one-connection RTSP server on 127.0.0.1 that answers OPTIONS, DESCRIBE (one MP2T track),
     * SETUP (the client's own Transport followed by {@code replyExtra}), PLAY and TEARDOWN, and
     * records every request head. From the PLAY on it sends the media's datagrams, over and
     * over, from a socket bound to {@code mediaFrom} to the RTP port the SETUP asked for.
     */
    private static final class UdpSessionServer implements AutoCloseable {
        final List<String> requests = new CopyOnWriteArrayList<>();
        private final String replyExtra;
        private final ServerSocket listener;
        private final DatagramSocket media;
        private final AtomicBoolean stop = new AtomicBoolean();
        private final Thread thread;
        private volatile Thread sender;

        UdpSessionServer(String replyExtra, String mediaFrom) throws IOException {
            this.replyExtra = replyExtra;
            this.media = new DatagramSocket(new InetSocketAddress(InetAddress.getByName(mediaFrom), 0));
            this.listener = new ServerSocket(0, 1, InetAddress.getLoopbackAddress());
            this.thread = new Thread(this::serve, "udp-session-server");
            thread.setDaemon(true);
            thread.start();
        }

        RtspClientConfig.Builder udpConfig() {
            return RtspClientConfig.builder("rtsp://127.0.0.1:" + listener.getLocalPort() + "/live")
                .transportPref(TransportPref.UDP)
                .keepalive(false);
        }

        String setup() {
            return requests.stream().filter(r -> r.startsWith("SETUP ")).findFirst().orElseThrow();
        }

        @Override public void close() throws Exception {
            stop.set(true);
            listener.close();
            thread.join(10_000);
            Thread s = sender;
            if (s != null) s.join(10_000);
            media.close();
            if (thread.isAlive()) throw new AssertionError("the RTSP server thread did not end");
        }

        private void sendMedia(int rtpPort) {
            try {
                List<byte[]> datagrams = tsDatagrams();
                InetSocketAddress to = new InetSocketAddress(InetAddress.getLoopbackAddress(), rtpPort);
                while (!stop.get()) {
                    for (byte[] d : datagrams) media.send(new DatagramPacket(d, d.length, to));
                    Thread.sleep(20);
                }
            } catch (Exception ignored) {
                // close() closed the socket
            }
        }

        private void serve() {
            try (Socket sock = listener.accept()) {
                sock.setSoTimeout(10_000);
                InputStream in = sock.getInputStream();
                OutputStream out = sock.getOutputStream();
                int rtpPort = 0;
                while (!stop.get()) {
                    String req = RawRtspPeer.readRequest(in);
                    if (req == null) return;
                    requests.add(req);
                    String method = req.split(" ", 2)[0];
                    String extra = "";
                    byte[] body = new byte[0];
                    switch (method) {
                        case "DESCRIBE" -> {
                            body = SDP.getBytes(StandardCharsets.US_ASCII);
                            extra = "Content-Type: application/sdp\r\nContent-Length: " + body.length + "\r\n";
                        }
                        case "SETUP" -> {
                            String transport = RawRtspPeer.header(req, "Transport");
                            int at = transport.indexOf("client_port=");
                            if (at >= 0) {
                                String ports = transport.substring(at + "client_port=".length()).split(";", 2)[0];
                                rtpPort = Integer.parseInt(ports.split("-")[0]);
                            }
                            extra = "Session: DEADBEEF;timeout=60\r\nTransport: " + transport + replyExtra + "\r\n";
                        }
                        case "PLAY", "TEARDOWN" -> extra = "Session: DEADBEEF\r\n";
                        default -> { }
                    }
                    String cseq = RawRtspPeer.header(req, "CSeq");
                    out.write(("RTSP/1.0 200 OK\r\nCSeq: " + (cseq.isEmpty() ? "1" : cseq) + "\r\n"
                        + extra + "\r\n").getBytes(StandardCharsets.US_ASCII));
                    out.write(body);
                    out.flush();
                    if (method.equals("PLAY") && rtpPort > 0 && sender == null) {
                        int port = rtpPort;
                        Thread s = new Thread(() -> sendMedia(port), "udp-session-media");
                        s.setDaemon(true);
                        sender = s;
                        s.start();
                    }
                }
            } catch (IOException ignored) {
                // the client closed the connection, or close() closed the sockets
            }
        }
    }
}
