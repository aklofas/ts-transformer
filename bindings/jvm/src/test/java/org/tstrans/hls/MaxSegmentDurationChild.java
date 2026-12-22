package org.tstrans.hls;

import java.nio.file.Path;
import org.tstrans.TestSupport;

/**
 * Child-JVM entry point for {@link MuxPublisherTest}: sends video through a publisher that has a
 * maximum segment duration. A child, because the log bridge reads {@code TSTRANS_LOG} once, when
 * the native library loads.
 */
public final class MaxSegmentDurationChild {
    private MaxSegmentDurationChild() {}

    public static void main(String[] args) throws Exception {
        HlsPublisher source = HlsPublisher.builder().noServer().outputDir(Path.of(args[0]).toString())
            .segmentDurationMs(1000).maxSegmentDurationMs(1500).build();
        MuxPublisher mp = MuxPublisher.withConfigHls(source, MuxPublisherTest.video());
        for (int i = 0; i < 2; i++) mp.pushVideo(TestSupport.syntheticH264Idr(), i * 3_000L, true);
        mp.finishIntoPublisher().finish();
    }
}
