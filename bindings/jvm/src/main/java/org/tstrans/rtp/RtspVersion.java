package org.tstrans.rtp;

/**
 * Wire-time RTSP version. Mirrors tst-py {@code tstrans.rtp.RtspVersion}.
 *
 * <p>{@code V2_0} overrides the URL's {@code ?rtsp_version=} key; {@code V1_0}
 * (the default) leaves the URL in charge.
 */
public enum RtspVersion {
    V1_0(0), V2_0(1);

    private final int code;

    RtspVersion(int code) { this.code = code; }

    /** The code the native layer takes: 0 leave the URL in charge, 1 {@code RTSP/2.0}. */
    int code() { return code; }
}
