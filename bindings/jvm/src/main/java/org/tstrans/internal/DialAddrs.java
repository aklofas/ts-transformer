package org.tstrans.internal;

import java.io.ByteArrayOutputStream;
import java.net.Inet6Address;
import java.net.InetAddress;
import java.util.List;
import java.util.Objects;

/**
 * Packs the addresses of a {@code connectTo} setting for the native layer.
 *
 * <p><b>Implementation detail.</b> Public only so the sibling packages can call it; the module
 * does not export this package. The layout is, for each address, its length in one byte (4 or 16)
 * and its bytes. The native layer refuses an empty list and an address that names no single host.
 */
public final class DialAddrs {
    private DialAddrs() {}

    /**
     * The addresses of {@code addrs}, packed.
     *
     * @param addrs the addresses to dial
     * @return the packed addresses, in order
     * @throws NullPointerException if {@code addrs} or an element is {@code null}
     * @throws IllegalArgumentException for an IPv6 address with a scope, which a dial would drop
     */
    public static byte[] encode(List<InetAddress> addrs) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        for (InetAddress addr : Objects.requireNonNull(addrs, "connectTo")) {
            Objects.requireNonNull(addr, "connectTo element");
            if (addr instanceof Inet6Address v6
                    && (v6.getScopeId() != 0 || v6.getScopedInterface() != null)) {
                throw new IllegalArgumentException("connectTo: " + v6.getHostAddress()
                    + " has a scope, which a dial address cannot carry");
            }
            byte[] ip = addr.getAddress();
            out.write(ip.length);
            out.writeBytes(ip);
        }
        return out.toByteArray();
    }
}
