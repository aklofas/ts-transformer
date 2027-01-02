package org.tstrans.shells;

import org.tstrans.BindingException;
import org.tstrans.NativeHandle;
import org.tstrans.NativeLoader;
import org.tstrans.srt.SrtStats;

/**
 * Pre-muxed TS bytes in, any transport out. Opened from any transport's URL
 * ({@code srt://}, {@code rtp://}, {@code udp://}, {@code tcp://}, {@code tcps://},
 * {@code rist://}); a transport failure throws that transport's exception
 * ({@code SrtException}, {@code RtpException}, {@code UdpException},
 * {@code TcpException}, {@code RistException}), each a {@link BindingException}.
 * Per-transport options are URL query keys.
 *
 * <p>Pre-muxed TS bytes are pushed via {@link #sendBytes(byte[])}. The sender
 * frames bytes into 7-packet (1316-byte) messages; call {@link #flush()} to emit
 * a partial bundle.
 *
 * <p><b>Thread safety:</b> a single {@code Sender} is NOT thread-safe. Use one
 * sender per thread, or guard with external synchronisation.
 *
 * <p><b>Closing:</b> use try-with-resources or call {@link #close()} explicitly.
 * After close, further calls throw {@code IllegalStateException}.
 *
 * <p><b>Byte-copy posture (JDK 17):</b> {@code sendBytes} copies the supplied
 * array across the JNI boundary; a zero-copy path (FFM {@code MemorySegment})
 * is JDK-22+ only and will be added in a future release.
 *
 * <p><b>Cancellation:</b> call {@link #cancelHandle()} to obtain a
 * {@link CancelHandle}; invoking {@code cancel()} on any handle wakes a thread
 * parked in {@link #sendBytes}, causing that call to throw the transport's
 * exception with kind {@code CLOSED}.
 *
 * <p>Mirrors {@code tstrans.shells.Sender} in tst-py.
 */
public class Sender extends NativeHandle {
    static { NativeLoader.load(); }

    /** Wrap a native handle returned by {@link #openHandle(String)}. */
    protected Sender(long handle) { setHandle(handle); }

    /**
     * Open a sender on the transport named by the URL's scheme.
     *
     * <p>The open connects (or binds) before it returns: an {@code srt://} URL
     * must use {@code mode=caller} (the default).
     *
     * @param url {@code scheme://...} with per-transport query options
     * @return a connected {@code Sender}
     * @throws IllegalArgumentException if the scheme is not one of the six above
     * @throws BindingException the transport's exception for a malformed URL or a
     *     connect failure
     */
    public static Sender open(String url) throws BindingException {
        return new Sender(openHandle(url));
    }

    /**
     * Same as {@link #open(String)}, under {@code cancel}: an object already
     * cancelled refuses the open before the URL is parsed, and nothing is
     * dialled. A cancel while an {@code srt://} connect runs ends it (once its
     * address is resolved); another scheme's connect runs to its end. Either way
     * the open then throws {@code CLOSED} and a connection it had made is closed
     * again (see {@link OpenCancel}).
     *
     * @param url    {@code scheme://...} with per-transport query options
     * @param cancel the open's cancel; {@code null} is the same as {@link #open(String)}
     * @return a connected {@code Sender}
     * @throws IllegalArgumentException if the scheme is not one of the six above
     * @throws IllegalStateException if {@code cancel} is closed
     * @throws BindingException as in {@link #open(String)}; kind {@code CLOSED}
     *     when {@code cancel} was cancelled by the time the open finished
     */
    public static Sender open(String url, OpenCancel cancel) throws BindingException {
        return new Sender(nOpen(url, cancel));
    }

    /**
     * Open the native sender and return its handle, for a subclass's own
     * factory. Same contract as {@link #open(String)}.
     *
     * @param url {@code scheme://...} with per-transport query options
     * @return the native handle, to pass to the constructor
     * @throws IllegalArgumentException if the scheme is not supported
     * @throws BindingException the transport's exception
     */
    protected static long openHandle(String url) throws BindingException {
        return nOpen(url, null);
    }

    /**
     * Send one chunk of pre-muxed TS bytes. Blocks until the transport accepts
     * the bytes. Partial bundles are buffered until the next call or
     * {@link #flush()}.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @param data TS bytes to send (any length; need not be packet-aligned)
     * @throws IllegalStateException if the sender is closed
     * @throws BindingException the transport's exception: {@code BACKPRESSURE}
     *     if the send queue is full (retry), {@code BROKEN} if the transport is
     *     dead, {@code CLOSED} if cancelled, {@code INPUT_MALFORMED} if the TS
     *     framing is lost
     */
    public void sendBytes(byte[] data) throws BindingException {
        ensureOpen("Sender is closed");
        nSendBytes(peekHandle(), data);
    }

    /**
     * Flush any buffered partial TS bundle. Use after the last {@link #sendBytes}
     * call in a logical unit to ensure all bytes reach the peer.
     *
     * <p>A stream of one or two TS packets is sent too. While no byte has been skipped
     * and no packet boundary has failed, the whole packets held are sent when every
     * packet boundary present reads the sync byte {@code 0x47}, the first byte of a
     * trailing partial packet included. Once a byte was skipped or a boundary failed, a
     * flush sends nothing more until three consecutive packet starts read the sync byte
     * (two whole packets and the first byte of a third are enough); {@link #finish()}
     * sends or reports what is then held back.
     *
     * <p>A flush is your word that what was sent so far is a stream, and it costs
     * something when that is wrong. If the first 188 to 376 bytes only look aligned
     * ({@code 0x47} at offset 0, and at offset 188 when more than 188 bytes are held) and
     * are flushed before a third boundary could refute them, those 188 or 376 bytes are
     * sent although they are not packets, and when they were the head of a real stream
     * off that grid (a stream joined mid-packet whose first byte happens to read
     * {@code 0x47}), the real packets that start inside them are lost with them: one for
     * 188 bytes, two for 376; without the flush the sender finds the real grid and sends
     * them. The sender is then in step with the first byte's grid, so a later
     * {@code sendBytes} or {@code flush} can send 188 more bytes that are not a packet
     * before a boundary fails, and that costs the real packet that starts inside them
     * too. It takes a flush (or the end of the stream) inside the first 376 bytes, a
     * flush with fewer than 188 bytes held sends nothing, and for random bytes it happens
     * to about one start in 256.
     *
     * <p>After {@code cancelHandle().cancel()} this throws the transport's
     * {@code CLOSED}, buffered data included.
     *
     * @throws IllegalStateException if the sender is closed
     * @throws BindingException the transport's exception on failure
     */
    public void flush() throws BindingException {
        ensureOpen("Sender is closed");
        nFlush(peekHandle());
    }

    /**
     * End the stream, then close the transport. Unlike {@link #close()} it sends what
     * is still buffered and reports the loss it can see: it sends what {@link #flush()}
     * sends, then makes one
     * end-of-stream pass over what the sender still holds: packets behind damage that a
     * later {@link #sendBytes} would have confirmed (three consecutive packet starts
     * reading {@code 0x47}: two whole packets and the first byte of a third are enough)
     * are sent now, because no later call comes. It does NOT cancel first, so a transport
     * that queues (an RTSP push from {@code RtspPushSession.intoSender()}) writes its
     * queue before it ends (queued media that was lost is not reported here but by the
     * session's {@code closeOutcome()}); a {@link #sendBytes} parked on another thread holds the
     * sender and {@code finish()} waits behind it. The sender is closed either way, so
     * call it once: after a call that threw, every later one throws {@code CLOSED}. A
     * second call after one that succeeded, and a call after {@link #close()}, do
     * nothing. The handle still needs
     * {@link #close()} afterwards, which then does nothing more.
     *
     * <p>It throws the error that says why something was left (what was not yet sent is
     * then abandoned).
     * Without one, it throws the transport's exception with kind {@code INPUT_MALFORMED}
     * when bytes are left that it could not send as whole aligned TS packets, after
     * sending everything it could: a partial last packet, packets behind skipped bytes
     * that three packet starts reading {@code 0x47} do not confirm (two whole packets and
     * a first byte reading {@code 0x47} do), bytes that are not TS. Bytes the scan
     * skipped on the way (a good packet in front of damage early in the stream among
     * them) are dropped without that report.
     *
     * <p>Over {@code tcp://} and {@code tcps://} the close waits as {@link #close()}
     * does, and throws {@code BROKEN} (before {@code INPUT_MALFORMED}) when it could not
     * deliver what the sends accepted: TLS records the receiver had not taken when the
     * close gave up (it took none for that bound, or 5 s had passed), or what the
     * kernel still held when the receiver reset the connection
     * during the close or kept sending past the close's limit (16 MiB, where a read counts
     * as at least 1 KiB). For TLS records the message counts the bytes of those records;
     * for the rest, on Linux and Android, it counts the bytes the sender's
     * kernel had not yet sent; bytes the receiver had acknowledged but not read are not
     * counted, and a reset that loses only those throws nothing. macOS and Windows give
     * no count: there a reset during the close, or a receiver that kept sending past that
     * limit, throws {@code BROKEN} whenever the last send met a full send buffer or, over
     * {@code tcps://}, the close began with TLS records still to write, also when the
     * receiver had read everything.
     *
     * <p>It throws {@code BROKEN} after a send that threw {@code BROKEN}, and over
     * {@code srt://} it can also do so when the connection was lost before the end,
     * even if the receiver has everything.
     *
     * <p>After {@code cancelHandle().cancel()} every call throws the transport's
     * {@code CLOSED}, a repeated one included.
     *
     * @throws BindingException the transport's exception: the error that says why something was left,
     *     else {@code BROKEN} for what the close could not deliver, else
     *     {@code INPUT_MALFORMED} for bytes it could not send as TS
     */
    public void finish() throws BindingException {
        long h = peekHandle();
        if (h == 0) return;            // already closed: quiet, like a second finish
        nFinish(h);
    }

    /**
     * Return a shareable cancel handle. Calling {@link CancelHandle#cancel()}
     * on any handle wakes a thread parked in {@link #sendBytes}; that call
     * throws the transport's exception with kind {@code CLOSED}.
     *
     * @return a new {@link CancelHandle}
     * @throws IllegalStateException if the sender is closed
     */
    public CancelHandle cancelHandle() {
        ensureOpen("Sender is closed");
        return new CancelHandle(nCancelHandle(peekHandle()));
    }

    /**
     * Scheme-neutral 16-field wire stats snapshot, the same on every transport.
     * A newly-opened transport with no traffic yet yields a zeroed snapshot.
     *
     * <p>What the fields mean per scheme (every other field reads 0 on these):
     * <table>
     * <caption>socketStats() fields by scheme</caption>
     * <tr><th>scheme</th><th>bytes / packets</th><th>packetsDropped*</th><th>other</th></tr>
     * <tr><td>{@code udp://}</td><td>bytes; a packet is one datagram</td>
     *     <td>socket send / receive errors</td><td></td></tr>
     * <tr><td>{@code tcp://}</td><td>bytes; a packet is one {@code send} / {@code recv} call</td>
     *     <td>send / receive errors</td><td></td></tr>
     * <tr><td>{@code rist://}</td><td>bytes and packets</td>
     *     <td>{@code packetsDroppedRecv}: librist's lost-packet count plus oversize or malformed
     *     blocks the receiver dropped</td>
     *     <td>{@code packetsRetransmitted} (a sender's count; a receiver reads 0),
     *     {@code linkBandwidthBps} (librist's estimate),
     *     {@code rttUs}</td></tr>
     * </table>
     * On a receiver the send-side counters read 0, and on a sender the receive-side ones do;
     * {@code packetsDroppedSend} is always 0 on {@code rist://}.
     *
     * <p>On {@code rist://} librist reports its part once a second, so the lost count,
     * {@code packetsRetransmitted}, {@code linkBandwidthBps} and {@code rttUs} lag, and
     * {@code linkBandwidthBps} can read 0 for a long time (it stayed 0 on a loopback link), and
     * librist measures the round trip in whole milliseconds, so {@code rttUs} reads 0 for a round
     * trip under 1&nbsp;ms; neither 0 means there is no link. The byte and packet counts the
     * wrapper keeps itself are not delayed, but a receiver's {@code bytesReceived} and
     * {@code packetsReceived} count what the transport has read, a whole block at a time (a
     * datagram or a read on {@code udp://} and {@code tcp://}, a block, 1316 bytes from this
     * library's senders, on {@code rist://}), so they can run ahead of what the receiving calls
     * have returned so far. The call waits behind a receive or send parked on another thread.
     *
     * @return the wire-stats snapshot
     * @throws IllegalStateException if the sender is closed
     */
    public SocketStats socketStats() {
        ensureOpen("Sender is closed");
        return nSocketStats(peekHandle());
    }

    /**
     * SRT-specific stats snapshot (RTT, estimated bandwidth, symmetric loss
     * split).
     *
     * @return the SRT stats
     * @throws IllegalStateException if the sender is closed
     * @throws UnsupportedOperationException unless the sender was opened from an
     *     {@code srt://} URL
     * @throws BindingException {@code SrtException} if the stats call fails
     */
    public SrtStats srtStats() throws BindingException {
        ensureOpen("Sender is closed");
        return nSrtStats(peekHandle());
    }

    /**
     * Close the sender. Cancels first, so a {@link #sendBytes} parked on another
     * thread ends with the transport's {@code CLOSED} and this call returns
     * promptly; a partial bundle in the framing buffer is not delivered, so
     * {@link #finish()} (or {@link #flush()}) first when the tail matters.
     * That cancel is not yours: the connection closes in order, and over
     * {@code tcp://} and {@code tcps://} the close waits for the receiver to take
     * what was sent: up to twice the round trip (250 ms to 5 s; 250 ms on Android),
     * counted over
     * {@code tcps://} from the last bytes the kernel took, and 5 s at most in all.
     * After your own
     * {@code cancelHandle().cancel()}, a {@code tcp://} or {@code tcps://}
     * connection is reset instead when bytes the sender wrote have not left the
     * machine. Idempotent. After close, further calls throw
     * {@code IllegalStateException}, except {@link #finish()}, which does nothing.
     */
    @Override public void close() { super.close(); }

    /**
     * Return {@code true} while the sender owns a live transport. A send in
     * flight on another thread counts as live.
     *
     * @return liveness state of the underlying transport
     */
    public boolean isAlive() {
        long h = peekHandle();
        return h != 0 && nIsAlive(h);
    }

    @Override protected void nativeClose(long h) { nClose(h); }

    private static native long    nOpen(String url, OpenCancel cancel) throws BindingException;
    private static native void    nSendBytes(long handle, byte[] data) throws BindingException;
    private static native void    nFlush(long handle) throws BindingException;
    private static native void    nFinish(long handle) throws BindingException;
    private static native long    nCancelHandle(long handle);
    private static native SocketStats nSocketStats(long handle);
    private static native SrtStats    nSrtStats(long handle) throws BindingException;
    private static native void    nClose(long handle);
    private static native boolean nIsAlive(long handle);
}
