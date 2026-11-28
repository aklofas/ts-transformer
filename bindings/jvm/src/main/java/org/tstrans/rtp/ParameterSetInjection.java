package org.tstrans.rtp;

/**
 * Controls whether cached SPS/PPS are injected before IDR frames.
 *
 * <p>Mirrors {@code tst_rtp::ParameterSetInjection}. The JNI layer
 * passes {@link #code()} to Rust; the codes are stable across releases.
 *
 * <ul>
 *   <li>{@link #NONE} — pass NALUs through exactly as received.
 *   <li>{@link #BEFORE_IDR} — give every IDR access unit each cached SPS and
 *       PPS NALU (one per id) it does not carry itself, after an access unit
 *       delimiter it starts with and after its own sets of an earlier kind
 *       (the default). Enables random-access decoding without re-signalling
 *       parameter sets out-of-band.
 * </ul>
 */
public enum ParameterSetInjection {
    /** No injection — NALUs are passed through exactly as received. Code 0. */
    NONE(0),
    /** Give every IDR access unit each cached SPS and PPS (one per id) it lacks. Code 1. Default. */
    BEFORE_IDR(1);

    private final int code;

    ParameterSetInjection(int code) {
        this.code = code;
    }

    /** @return the value native code receives for this constant; stable across releases. */
    public int code() {
        return code;
    }
}
