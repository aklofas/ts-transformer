package org.tstrans.klv;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.List;
import org.junit.jupiter.api.Test;

/**
 * Items a decode keeps on the record and every encoder writes back: zero-length items
 * ({@code zeroLengthTags}), ST 1201 specials of the ST 0903 sets ({@code imapbSpecials}) and the
 * multi-use ST 0601 Items 100 and 101 ({@code segmentLocalSets}, {@code amendLocalSets}).
 */
class WriteBackTest {

    private static final String BARE_UL_HEX = "060e2b34020b01010e01030101000000";

    private static final byte[] TIMESTAMP = {0, 6, 10, 36, 24, 30, 64, 0};

    private static UasDatalinkLs.Builder uas() {
        return new UasDatalinkLs.Builder()
                .universalLabel(ByteBuffer.wrap(HexFormat.of().parseHex(BARE_UL_HEX)));
    }

    private static byte[] bytes(int... v) {
        byte[] out = new byte[v.length];
        for (int i = 0; i < v.length; i++) out[i] = (byte) v[i];
        return out;
    }

    private static byte[] concat(byte[]... parts) {
        int n = 0;
        for (byte[] p : parts) n += p.length;
        byte[] out = new byte[n];
        int at = 0;
        for (byte[] p : parts) {
            System.arraycopy(p, 0, out, at, p.length);
            at += p.length;
        }
        return out;
    }

    private static List<byte[]> arrays(List<ByteBuffer> buffers) {
        List<byte[]> out = new ArrayList<>();
        for (ByteBuffer b : buffers) {
            byte[] a = new byte[b.remaining()];
            b.duplicate().get(a);
            out.add(a);
        }
        return out;
    }

    private static void assertSets(List<byte[]> want, List<ByteBuffer> got) {
        List<byte[]> have = arrays(got);
        assertEquals(want.size(), have.size());
        for (int i = 0; i < want.size(); i++) assertArrayEquals(want.get(i), have.get(i));
    }

    private static byte[] vmtiWire(byte[] tail) {
        return concat(bytes(2, 8), TIMESTAMP, bytes(4, 1, 6), tail);
    }

    // ST 0601 zero-length items

    @Test
    void uasZeroLengthItemsAreKeptAndWrittenBack() throws Exception {
        UasDatalinkLs rec = uas().zeroLengthTags(List.of(3L, 4L)).build();
        byte[] wire = Klv.encodeUasDatalink(rec);
        UasDatalinkLs decoded = Klv.decodeUasDatalink(wire);
        assertEquals(List.of(3L, 4L), decoded.zeroLengthTags());
        assertTrue(decoded.fieldErrors().isEmpty());
        assertArrayEquals(wire, Klv.encodeUasDatalink(decoded));
    }

    @Test
    void uasClearingZeroLengthTagsDropsTheItems() throws Exception {
        byte[] with = Klv.encodeUasDatalink(uas().zeroLengthTags(List.of(3L, 4L)).build());
        byte[] without = Klv.encodeUasDatalink(uas().build());
        assertNotEquals(with.length, without.length);
        assertTrue(Klv.decodeUasDatalink(without).zeroLengthTags().isEmpty());
    }

    @Test
    void newListsDefaultToEmpty() {
        UasDatalinkLs rec = uas().build();
        assertTrue(rec.zeroLengthTags().isEmpty());
        assertTrue(rec.segmentLocalSets().isEmpty());
        assertTrue(rec.amendLocalSets().isEmpty());
        VmtiLs vmti = new VmtiLs.Builder().build();
        assertTrue(vmti.zeroLengthTags().isEmpty());
        assertTrue(vmti.imapbSpecials().isEmpty());
        VTargetPack pack = new VTargetPack.Builder().build();
        assertTrue(pack.zeroLengthTags().isEmpty());
        assertTrue(pack.imapbSpecials().isEmpty());
    }

    // ST 0601 Items 100 and 101

    @Test
    void twoSegmentAndTwoAmendSetsRoundTripInOrder() throws Exception {
        List<ByteBuffer> segments = List.of(ByteBuffer.wrap(bytes(1, 2, 3)), ByteBuffer.wrap(bytes(4, 5)));
        List<ByteBuffer> amends = List.of(ByteBuffer.wrap(bytes(6)), ByteBuffer.wrap(bytes(7, 8)));
        byte[] wire = Klv.encodeUasDatalink(
                uas().segmentLocalSets(segments).amendLocalSets(amends).build());
        UasDatalinkLs decoded = Klv.decodeUasDatalink(wire);
        assertSets(List.of(bytes(1, 2, 3), bytes(4, 5)), decoded.segmentLocalSets());
        assertSets(List.of(bytes(6), bytes(7, 8)), decoded.amendLocalSets());
        assertArrayEquals(wire, Klv.encodeUasDatalink(decoded));
    }

    @Test
    void theRecordDoesNotAliasTheCallersSegmentList() {
        List<ByteBuffer> mine = new ArrayList<>();
        mine.add(ByteBuffer.wrap(bytes(1)));
        UasDatalinkLs rec = uas().segmentLocalSets(mine).build();
        mine.clear();
        assertEquals(1, rec.segmentLocalSets().size());
        assertThrows(UnsupportedOperationException.class, () -> rec.segmentLocalSets().add(ByteBuffer.wrap(bytes(2))));
    }

    // ST 0903

    @Test
    void vmtiZeroLengthItemAndSpecialsAreKeptAndWrittenBack() throws Exception {
        byte[] wire = vmtiWire(bytes(5, 0, 11, 2, 0xE0, 0, 12, 2, 0xC1, 0));
        VmtiLs decoded = Klv.decodeVmti(wire);
        assertEquals(List.of(5L), decoded.zeroLengthTags());
        assertEquals(
                List.of(new ImapbSpecialEntry(11, "below_min", 0L), new ImapbSpecialEntry(12, "user_defined", 256L)),
                decoded.imapbSpecials());
        assertTrue(decoded.fieldErrors().isEmpty());
        assertArrayEquals(wire, Klv.encodeVmti(decoded));
    }

    @Test
    void vmtiPackZeroLengthItemAndSpecialAreKeptAndWrittenBack() throws Exception {
        byte[] pack = bytes(1, 0x03, 0, 0x0C, 2, 0xC1, 0);
        byte[] series = concat(bytes(pack.length), pack);
        byte[] wire = vmtiWire(concat(bytes(101, series.length), series));
        VmtiLs decoded = Klv.decodeVmti(wire);
        VTargetPack p = decoded.targets().get(0);
        assertEquals(List.of(3L), p.zeroLengthTags());
        assertEquals(List.of(new ImapbSpecialEntry(12, "user_defined", 256L)), p.imapbSpecials());
        assertTrue(p.fieldErrors().isEmpty());
        assertArrayEquals(wire, Klv.encodeVmti(decoded));
    }

    @Test
    void vmtiBuilderSetsEachListAndEncodeWritesThem() throws Exception {
        VmtiLs rec = new VmtiLs.Builder()
                .precisionTimeStamp(1_700_000_000_000_000L)
                .versionNumber(6)
                .zeroLengthTags(List.of(5L))
                .imapbSpecials(List.of(new ImapbSpecialEntry(11, "below_min", 0L)))
                .build();
        VmtiLs back = Klv.decodeVmti(Klv.encodeVmti(rec));
        assertEquals(List.of(5L), back.zeroLengthTags());
        assertEquals(List.of(new ImapbSpecialEntry(11, "below_min", 0L)), back.imapbSpecials());
        assertNotEquals(rec, new VmtiLs.Builder().precisionTimeStamp(1_700_000_000_000_000L).versionNumber(6).build());
    }

    @Test
    void vmtiAboveMaximumSignalLeavesTheRangeEndBesideItsEntry() throws Exception {
        byte[] wire = vmtiWire(bytes(11, 2, 0xE1, 0));
        VmtiLs decoded = Klv.decodeVmti(wire);
        assertEquals(180.0, decoded.horizontalFov());
        assertEquals(List.of(new ImapbSpecialEntry(11, "above_max", 0L)), decoded.imapbSpecials());
        assertTrue(decoded.fieldErrors().isEmpty());
        assertArrayEquals(wire, Klv.encodeVmti(decoded));
    }

    @Test
    void vmtiAChangedFieldIsWrittenAsItsValue() throws Exception {
        VmtiLs decoded = Klv.decodeVmti(vmtiWire(bytes(11, 2, 0xE1, 0)));
        VmtiLs changed = new VmtiLs.Builder()
                .precisionTimeStamp(decoded.precisionTimeStamp())
                .versionNumber(6)
                .horizontalFov(90.0)
                .imapbSpecials(decoded.imapbSpecials())
                .build();
        VmtiLs back = Klv.decodeVmti(Klv.encodeVmti(changed));
        assertEquals(90.0, back.horizontalFov(), 0.01);
        assertTrue(back.imapbSpecials().isEmpty());
    }

    @Test
    void vmtiPackBelowMinimumSignalLeavesTheRangeEndBesideItsEntry() throws Exception {
        byte[] pack = bytes(1, 0x0C, 2, 0xE0, 0);
        byte[] series = concat(bytes(pack.length), pack);
        byte[] wire = vmtiWire(concat(bytes(101, series.length), series));
        VmtiLs decoded = Klv.decodeVmti(wire);
        VTargetPack p = decoded.targets().get(0);
        assertEquals(-900.0, p.centroidHae());
        assertEquals(List.of(new ImapbSpecialEntry(12, "below_min", 0L)), p.imapbSpecials());
        assertArrayEquals(wire, Klv.encodeVmti(decoded));
    }

    @Test
    void anEmptySegmentEntryIsLeftOutByTheEncoderAndRefusedByTheStrictOne() throws Exception {
        List<ByteBuffer> two = List.of(ByteBuffer.wrap(bytes('a')), ByteBuffer.wrap(bytes('b')));
        byte[] wire = Klv.encodeUasDatalink(uas().segmentLocalSets(two).build());
        UasDatalinkLs withEmpty = uas()
                .segmentLocalSets(List.of(
                        ByteBuffer.wrap(bytes('a')), ByteBuffer.wrap(new byte[0]), ByteBuffer.wrap(bytes('b'))))
                .build();
        assertArrayEquals(wire, Klv.encodeUasDatalink(withEmpty));
        assertThrows(org.tstrans.KlvEncodeException.class, () -> Klv.encodeUasDatalinkStrictCompliance(withEmpty));
    }
}
