package org.tstrans.rtp;

import java.net.InetAddress;
import java.util.Objects;
import java.util.Optional;

/**
 * The senders an RTSP session over UDP takes its media from: {@link #setupReply()} (the
 * default), {@link #any()} or {@link #ip(InetAddress)}. Set with
 * {@link RtspClientConfig.Builder#mediaSource(MediaSource)}. Mirrors tst-py
 * {@code RtspClientConfig.media_source}.
 *
 * <p>A sender's address is compared, never its port, and UDP does not authenticate it: a packet
 * that claims the taken address is accepted. Media from another address is dropped and counted
 * in {@link RtpStats#sourceRejected()}; unless {@link #any()}, a session's receivers take nothing
 * before the client's first PLAY (counted in {@link RtpStats#ssrcRejected()}). A session over
 * TCP-interleaved is not affected.
 */
public final class MediaSource {
    private static final MediaSource SETUP_REPLY = new MediaSource(0, null);
    private static final MediaSource ANY = new MediaSource(2, null);

    private final int code;
    private final InetAddress address; // null except for ip()

    private MediaSource(int code, InetAddress address) {
        this.code = code;
        this.address = address;
    }

    /**
     * The RTSP server's own address and the address the SETUP reply names in {@code source=}:
     * both are the server's as far as the client can know (a server behind NAT may name its
     * private address); an IPv6 address may be in brackets, and a {@code :port} after the address
     * is not read. A {@code source=} that names no sender (an unspecified, multicast or broadcast
     * address, or one of the other address family than the control connection) is ignored. A host name is
     * resolved once, at SETUP: one that does not resolve to an address of the control
     * connection's family fails the connect with {@code RtspException(PROTOCOL)}, and one still
     * resolving at the request's deadline with {@code RtspException(TIMEOUT)}; {@link #any()} or
     * {@link #ip(InetAddress)} takes the media without it. The default.
     *
     * @return the setting
     */
    public static MediaSource setupReply() { return SETUP_REPLY; }

    /**
     * Every sender, as before this setting existed: the way back for a server whose media comes
     * from neither its own address nor the one its SETUP reply names.
     *
     * @return the setting
     */
    public static MediaSource any() { return ANY; }

    /**
     * Only {@code address}, whatever the SETUP reply says.
     * {@link RtspClientConfig.Builder#mediaSource(MediaSource)} refuses one no datagram can come
     * from (an unspecified, multicast or broadcast address).
     *
     * @param address the one sender taken
     * @return the setting
     * @throws NullPointerException if {@code address} is {@code null}
     */
    public static MediaSource ip(InetAddress address) {
        return new MediaSource(1, Objects.requireNonNull(address, "address"));
    }

    /** @return the address of an {@link #ip(InetAddress)} setting; empty for the other two */
    public Optional<InetAddress> address() { return Optional.ofNullable(address); }

    /** The kind code the native layer takes: 0 the SETUP reply, 1 one address, 2 any. */
    int code() { return code; }

    /** The address as the native layer takes it (4 or 16 bytes); {@code null} unless an address. */
    byte[] addressBytes() { return address == null ? null : address.getAddress(); }

    @Override public boolean equals(Object o) {
        return o instanceof MediaSource m && m.code == code && Objects.equals(m.address, address);
    }

    @Override public int hashCode() { return Objects.hash(code, address); }

    /** @return {@code setupReply}, {@code any} or {@code ip(<address>)} */
    @Override public String toString() {
        return switch (code) {
            case 0 -> "setupReply";
            case 2 -> "any";
            default -> "ip(" + address.getHostAddress() + ")";
        };
    }
}
