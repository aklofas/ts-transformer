package org.tstrans.internal;

import java.lang.reflect.Method;
import org.tstrans.HlsException;
import org.tstrans.NativeHandle;

/**
 * jni-test-hooks probe: raise an HlsException of the named kind from Rust, and hold the
 * slot of an {@code HlsPublisher} or a {@code MuxPublisher} as a push holds it.
 */
public final class HlsProbe {
    private HlsProbe() {}
    static { org.tstrans.NativeLoader.load(); }
    public static native void nRaise(String kind, String message) throws HlsException;

    /**
     * Hold the slot of the object of class {@code type} registered as {@code handle} for
     * {@code ms}; returns when it lets go. {@code false} for a closed handle.
     */
    public static native boolean nHoldSlot(String type, long handle, long ms);

    /** {@link #nHoldSlot} for {@code publisher} (an {@code HlsPublisher} or a {@code MuxPublisher}). */
    public static boolean holdSlot(NativeHandle publisher, long ms) {
        try {
            Method peek = NativeHandle.class.getDeclaredMethod("peekHandle");
            peek.setAccessible(true);
            return nHoldSlot(publisher.getClass().getName(), (long) peek.invoke(publisher), ms);
        } catch (ReflectiveOperationException e) {
            throw new AssertionError("cannot read the handle of " + publisher, e);
        }
    }
}
