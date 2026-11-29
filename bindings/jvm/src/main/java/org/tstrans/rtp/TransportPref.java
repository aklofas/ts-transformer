package org.tstrans.rtp;

/**
 * Transport preference at SETUP. {@code AUTO} leaves the URL in charge: UDP first with TCP
 * fallback on 461 for {@code rtsp://}, TCP-interleaved only for {@code rtsps://};
 * {@code UDP}/{@code TCP} force a single transport. Mirrors tst-py
 * {@code tstrans.rtp.TransportPref}.
 *
 * <p>{@code UDP} and {@code TCP} override the URL's {@code ?transport=} key;
 * {@code AUTO} leaves the URL in charge.
 */
public enum TransportPref {
    AUTO(0), UDP(1), TCP(2);

    private final int code;

    TransportPref(int code) { this.code = code; }

    /** The code the native layer takes: 0 leave the URL in charge, 1 UDP, 2 TCP-interleaved. */
    int code() { return code; }
}
