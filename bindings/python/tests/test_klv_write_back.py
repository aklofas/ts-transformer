"""Items a decode keeps on the record and every encoder writes back:
zero-length items (`zero_length_tags`), ST 1201 specials of the ST 0903 sets
(`imapb_specials`) and the multi-use ST 0601 Items 100 / 101
(`segment_local_sets`, `amend_local_sets`)."""

import dataclasses

import pytest

from tstrans.exceptions import KlvEncodeError
from tstrans.klv import (
    UasDatalinkLs,
    VmtiLs,
    VTargetPack,
    decode_uas_datalink,
    decode_vmti,
    encode_uas_datalink,
    encode_uas_datalink_strict_compliance,
    encode_vmti,
)

from _builders.klv_tlv import tlv
from _builders.st0601_wire import wrap_st0601_with_checksum

_TS = (1_700_000_000_000_000).to_bytes(8, "big")


def _uas_wire(tail: bytes) -> bytes:
    """Timestamp, the version item the encoder always writes, then `tail`
    (already in tag order), wrapped with a valid checksum."""
    return wrap_st0601_with_checksum(b"\x02\x08" + _TS + b"\x41\x01\x13" + tail)


def _vmti_wire(tail: bytes) -> bytes:
    return tlv(2, _TS) + tlv(4, b"\x06") + tail


def _vmti_with_pack(pack: bytes) -> bytes:
    series = bytes([len(pack)]) + pack
    return _vmti_wire(bytes([101, len(series)]) + series)


# ---------------------------------------------------------------------------
# ST 0601 zero-length items
# ---------------------------------------------------------------------------


def test_uas_zero_length_items_are_kept_and_written_back_at_their_place():
    # Items 3 and 4 sent with a zero length, in tag order before Item 65.
    wire = wrap_st0601_with_checksum(b"\x02\x08" + _TS + b"\x03\x00\x04\x00\x41\x01\x13")
    rec = decode_uas_datalink(wire)
    assert rec.zero_length_tags == (3, 4)
    assert rec.mission_id is None
    assert rec.field_errors == ()
    assert encode_uas_datalink(rec) == wire
    assert encode_uas_datalink_strict_compliance(rec) == wire


def test_uas_clearing_zero_length_tags_drops_the_items():
    wire = wrap_st0601_with_checksum(b"\x02\x08" + _TS + b"\x03\x00\x04\x00\x41\x01\x13")
    rec = dataclasses.replace(decode_uas_datalink(wire), zero_length_tags=())
    assert encode_uas_datalink(rec) == _uas_wire(b"")


def test_uas_zero_length_tags_default_replace_and_equality():
    assert UasDatalinkLs().zero_length_tags == ()
    rec = dataclasses.replace(UasDatalinkLs(), zero_length_tags=(3,))
    assert rec.zero_length_tags == (3,)
    assert rec != UasDatalinkLs()
    assert dataclasses.replace(rec, zero_length_tags=()) == UasDatalinkLs()


# ---------------------------------------------------------------------------
# ST 0601 Items 100 and 101 (multi-use)
# ---------------------------------------------------------------------------


def test_segment_and_amend_lists_default_to_the_empty_tuple():
    rec = UasDatalinkLs()
    assert rec.segment_local_sets == ()
    assert rec.amend_local_sets == ()


def test_two_segment_and_two_amend_sets_round_trip_in_order():
    wire = _uas_wire(b"\x64\x03abc\x64\x02de\x65\x02xy\x65\x01z")
    rec = decode_uas_datalink(wire)
    assert rec.segment_local_sets == (b"abc", b"de")
    assert rec.amend_local_sets == (b"xy", b"z")
    assert all(type(s) is bytes for s in rec.segment_local_sets + rec.amend_local_sets)
    assert encode_uas_datalink(rec) == wire
    assert encode_uas_datalink_strict_compliance(rec) == wire


def test_segment_and_amend_lists_encode_from_the_record():
    rec = UasDatalinkLs(segment_local_sets=(b"1", b"22"), amend_local_sets=(b"333",))
    back = decode_uas_datalink(encode_uas_datalink(rec))
    assert back.segment_local_sets == (b"1", b"22")
    assert back.amend_local_sets == (b"333",)


def test_a_zero_length_segment_occurrence_adds_none():
    rec = decode_uas_datalink(_uas_wire(b"\x64\x03abc\x64\x00"))
    assert rec.segment_local_sets == (b"abc",)


# ---------------------------------------------------------------------------
# ST 0903 VMTI set
# ---------------------------------------------------------------------------


def test_vmti_new_fields_default_to_the_empty_tuple():
    for rec in (VmtiLs(), VTargetPack(target_id=1)):
        assert rec.imapb_specials == ()
        assert rec.zero_length_tags == ()


def test_vmti_zero_length_item_and_specials_are_kept_and_written_back():
    wire = _vmti_wire(bytes([5, 0, 11, 2, 0xE0, 0, 12, 2, 0xC1, 0]))
    rec = decode_vmti(wire)
    assert rec.zero_length_tags == (5,)
    assert rec.imapb_specials == ((11, "below_min", 0), (12, "user_defined", 256))
    assert rec.field_errors == ()
    assert encode_vmti(rec) == wire


def test_vmti_pack_zero_length_item_and_special_are_kept_and_written_back():
    wire = _vmti_with_pack(bytes([1, 0x03, 0, 0x0C, 2, 0xC1, 0]))
    pack = decode_vmti(wire).targets[0]
    assert pack.zero_length_tags == (3,)
    assert pack.imapb_specials == ((12, "user_defined", 256),)
    assert pack.field_errors == ()
    assert encode_vmti(decode_vmti(wire)) == wire


def test_vmti_records_replace_and_compare_the_new_lists():
    rec = decode_vmti(_vmti_wire(bytes([5, 0, 11, 2, 0xE0, 0])))
    assert dataclasses.replace(rec, zero_length_tags=()) != rec
    assert dataclasses.replace(rec, imapb_specials=()) != rec
    assert dataclasses.replace(rec) == rec
    pack = VTargetPack(target_id=1, zero_length_tags=(3,), imapb_specials=((12, "below_min", 0),))
    assert dataclasses.replace(pack, zero_length_tags=()) != pack


def test_vmti_encode_writes_the_lists_of_a_constructed_record():
    rec = VmtiLs(
        precision_time_stamp=1_700_000_000_000_000,
        version_number=6,
        zero_length_tags=(5,),
        imapb_specials=((11, "below_min", 0),),
    )
    back = decode_vmti(encode_vmti(rec))
    assert back.zero_length_tags == (5,)
    assert back.imapb_specials == ((11, "below_min", 0),)


# ---------------------------------------------------------------------------
# Out-of-range signals leave the range end in the field; empty multi-use entries
# ---------------------------------------------------------------------------


def test_vmti_above_maximum_signal_leaves_the_range_end_beside_its_entry():
    wire = _vmti_wire(bytes([11, 2, 0xE1, 0]))
    rec = decode_vmti(wire)
    assert rec.horizontal_fov == 180.0
    assert rec.imapb_specials == ((11, "above_max", 0),)
    assert rec.field_errors == ()
    assert encode_vmti(rec) == wire


def test_vmti_a_changed_field_is_written_as_its_value():
    rec = dataclasses.replace(decode_vmti(_vmti_wire(bytes([11, 2, 0xE1, 0]))), horizontal_fov=90.0)
    back = decode_vmti(encode_vmti(rec))
    assert back.horizontal_fov == pytest.approx(90.0, abs=0.01)
    assert back.imapb_specials == ()


def test_vmti_pack_below_minimum_signal_leaves_the_range_end_beside_its_entry():
    wire = _vmti_with_pack(bytes([1, 0x0C, 2, 0xE0, 0]))
    rec = decode_vmti(wire)
    pack = rec.targets[0]
    assert pack.centroid_hae == -900.0
    assert pack.imapb_specials == ((12, "below_min", 0),)
    assert encode_vmti(rec) == wire
    changed = dataclasses.replace(rec, targets=(dataclasses.replace(pack, centroid_hae=100.0),))
    assert decode_vmti(encode_vmti(changed)).targets[0].imapb_specials == ()


def test_an_empty_segment_entry_is_left_out_by_the_encoder_and_refused_by_the_strict_one():
    wire = _uas_wire(b"\x64\x01a\x64\x01b")
    rec = dataclasses.replace(decode_uas_datalink(wire), segment_local_sets=(b"a", b"", b"b"))
    assert encode_uas_datalink(rec) == wire
    with pytest.raises(KlvEncodeError):
        encode_uas_datalink_strict_compliance(rec)

