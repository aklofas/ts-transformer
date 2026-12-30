package org.tstrans.hls;

import java.util.OptionalLong;

/**
 * Universal cross-publisher stats snapshot. Mirrors
 * {@code tst_core::publisher::PublisherStats}. The two optional durations are
 * carried as raw microseconds with {@code -1} meaning absent (JNI builds the
 * record from four longs); use the {@link OptionalLong} accessors.
 * {@code segmentsWritten} counts the segments begun so far, the one being
 * written included; one given up after a failed write is taken back, so it can
 * go down.
 */
public record PublisherStats(long segmentsWritten, long bytesWritten,
                             long currentSegmentAgeUsRaw, long lastSegmentDurationUsRaw) {
    /** Age of the open segment, microseconds; empty when no segment is open. */
    public OptionalLong currentSegmentAgeUs() {
        return currentSegmentAgeUsRaw < 0 ? OptionalLong.empty() : OptionalLong.of(currentSegmentAgeUsRaw);
    }

    /**
     * Duration of the last closed segment as the playlist lists it (held to the target
     * duration), microseconds; empty before the first cut.
     */
    public OptionalLong lastSegmentDurationUs() {
        return lastSegmentDurationUsRaw < 0 ? OptionalLong.empty() : OptionalLong.of(lastSegmentDurationUsRaw);
    }
}
