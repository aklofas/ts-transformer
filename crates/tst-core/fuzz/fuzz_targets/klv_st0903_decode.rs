//! Fuzz target — decode panic-freedom + decode → encode → decode
//! round-trip for `klv::st0903::decode`.
//!
//! `decode` may return `Err` on any input, but must not panic. For
//! inputs that decode successfully, `encode_to_vec` followed by a
//! second `decode` must yield an equal `VmtiLs` (modulo Tag 1
//! checksum, which `encode_to_vec` intentionally drops — the muxer
//! handles it externally). The standalone decoders get the same input,
//! and what `encode_to_vec_standalone` writes must pass
//! `decode_standalone`; the same round trip holds in standalone carriage,
//! for the input and for the input wrapped as a standalone packet (the
//! label, a length and a checksum the target computes, so that an input
//! reaches the standalone decoder without guessing its checksum).

#![no_main]
use libfuzzer_sys::fuzz_target;
use tst_core::klv::ImapbSpecial;
use tst_core::klv::checksum::checksum_running_sum_16;
use tst_core::klv::length::write_ber;
use tst_core::klv::st0903::{
    VMTI_LS_UL, VTargetPack, VmtiLs, decode, decode_standalone, decode_standalone_strict,
    decode_strict, encode_strict_compliance, encode_to_vec, encode_to_vec_standalone,
};

/// `body` as a standalone packet with its checksum: the label, the length,
/// the body, Tag 1.
fn standalone_packet(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = VMTI_LS_UL.to_vec();
    let mut len = [0u8; 9];
    let n = write_ber(body.len() + 4, &mut len).ok()?;
    out.extend_from_slice(&len[..n]);
    out.extend_from_slice(body);
    out.extend_from_slice(&[1, 2]);
    let sum = checksum_running_sum_16(&out);
    out.extend_from_slice(&sum.to_be_bytes());
    Some(out)
}

/// The rule a decode keeps for the two lists, at the top level and in each
/// pack: a tag has at most one entry across `imapb_specials` and
/// `zero_length_tags`, and none beside a set field but an out-of-range
/// signal beside the range end it leaves in its field. It is what lets the
/// round trip below compare the lists in tag order. And no zero-length
/// entry names an item mandatory in the carriage decoded (ST 0107.4-16):
/// the checksum, Items 4 and 6, standalone also Items 2, 11, 12 and 13.
fn assert_one_entry_per_unset_item(ls: &VmtiLs, standalone: bool) {
    entries_are_single_and_unset(
        &ls.imapb_specials,
        &ls.zero_length_tags,
        |tag| top_level_is_set(ls, tag),
        |tag| match tag {
            11 => Some((ls.horizontal_fov, 0.0, 180.0)),
            12 => Some((ls.vertical_fov, 0.0, 180.0)),
            _ => None,
        },
    );
    for &tag in &ls.zero_length_tags {
        let mandatory = matches!(tag, 1 | 4 | 6) || (standalone && matches!(tag, 2 | 11 | 12 | 13));
        assert!(!mandatory, "the mandatory item {tag} is listed zero-length");
    }
    for t in &ls.targets {
        entries_are_single_and_unset(
            &t.imapb_specials,
            &t.zero_length_tags,
            |tag| pack_item_is_set(t, tag),
            |tag| match tag {
                10 => Some((t.centroid_lat_offset, -19.2, 19.2)),
                11 => Some((t.centroid_lon_offset, -19.2, 19.2)),
                12 => Some((t.centroid_hae, -900.0, 19000.0)),
                13 => Some((t.bbox_top_left_lat_offset, -19.2, 19.2)),
                14 => Some((t.bbox_top_left_lon_offset, -19.2, 19.2)),
                15 => Some((t.bbox_bottom_right_lat_offset, -19.2, 19.2)),
                16 => Some((t.bbox_bottom_right_lon_offset, -19.2, 19.2)),
                _ => None,
            },
        );
    }
}

/// `imapb` gives an IMAPB item's field and range.
fn entries_are_single_and_unset(
    specials: &[(u32, ImapbSpecial)],
    zero_length_tags: &[u32],
    is_set: impl Fn(u32) -> bool,
    imapb: impl Fn(u32) -> Option<(Option<f64>, f64, f64)>,
) {
    let mut seen = std::collections::BTreeSet::new();
    for &(tag, special) in specials {
        assert!(seen.insert(tag), "tag {tag} has two entries");
        let end_held = match (imapb(tag), special) {
            (Some((Some(v), min, _)), ImapbSpecial::BelowMin) => v == min,
            (Some((Some(v), _, max)), ImapbSpecial::AboveMax) => v == max,
            _ => false,
        };
        assert!(
            !is_set(tag) || end_held,
            "tag {tag} has a special beside its set field"
        );
    }
    for &tag in zero_length_tags {
        assert!(seen.insert(tag), "tag {tag} has two entries");
        assert!(!is_set(tag), "tag {tag} has an entry beside its set field");
    }
}

fn top_level_is_set(ls: &VmtiLs, tag: u32) -> bool {
    match tag {
        1 => ls.checksum.is_some(),
        2 => ls.precision_time_stamp.is_some(),
        3 => ls.vmti_system_name.is_some(),
        4 => ls.version_number.is_some(),
        5 => ls.total_targets_in_frame.is_some(),
        6 => ls.num_targets_reported.is_some(),
        8 => ls.frame_width.is_some(),
        9 => ls.frame_height.is_some(),
        10 => ls.source_sensor.is_some(),
        11 => ls.horizontal_fov.is_some(),
        12 => ls.vertical_fov.is_some(),
        13 => ls.miis_id.is_some(),
        101 => !ls.targets.is_empty(),
        102 => ls.algorithm_series.is_some(),
        103 => ls.ontology_series.is_some(),
        _ => false,
    }
}

fn pack_item_is_set(t: &VTargetPack, tag: u32) -> bool {
    match tag {
        1 => t.centroid_pixel.is_some(),
        2 => t.bbox_top_left_pixel.is_some(),
        3 => t.bbox_bottom_right_pixel.is_some(),
        4 => t.priority.is_some(),
        5 => t.confidence_level.is_some(),
        6 => t.history.is_some(),
        7 => t.percentage_of_target_pixels.is_some(),
        8 => t.target_color.is_some(),
        9 => t.target_intensity.is_some(),
        10 => t.centroid_lat_offset.is_some(),
        11 => t.centroid_lon_offset.is_some(),
        12 => t.centroid_hae.is_some(),
        13 => t.bbox_top_left_lat_offset.is_some(),
        14 => t.bbox_top_left_lon_offset.is_some(),
        15 => t.bbox_bottom_right_lat_offset.is_some(),
        16 => t.bbox_bottom_right_lon_offset.is_some(),
        17 => t.target_location.is_some(),
        18 => t.geospatial_contour_series.is_some(),
        19 => t.centroid_pix_row.is_some(),
        20 => t.centroid_pix_col.is_some(),
        22 => t.algorithm_id.is_some(),
        23 => t.detection_status.is_some(),
        101 => t.vmask.is_some(),
        104 => t.vtracker.is_some(),
        105 => t.vchip.is_some(),
        106 => t.vchip_series.is_some(),
        107 => t.vobject_series.is_some(),
        _ => false,
    }
}

/// Once a record is shown to keep the rule above: the checksum unset (the
/// encoders compute their own or omit it) and the lists in tag order (a
/// decode lists them in wire order, the encoder writes in tag order).
fn normalise(ls: &mut VmtiLs) {
    ls.checksum = None;
    ls.imapb_specials.sort_by_key(|e| e.0);
    ls.zero_length_tags.sort_unstable();
    for t in &mut ls.targets {
        t.imapb_specials.sort_by_key(|e| e.0);
        t.zero_length_tags.sort_unstable();
    }
}

fuzz_target!(|data: &[u8]| {
    // Lenient + strict decoders: panic-freedom probe (preserves
    // pre-Phase-6 coverage on decode_strict).
    let _ = decode_strict(data);
    let _ = decode_standalone_strict(data);

    // Standalone carriage with itself: decode → encode → decode, on the
    // input and on the input wrapped as a packet.
    for packet in [Some(data.to_vec()), standalone_packet(data)]
        .into_iter()
        .flatten()
    {
        let Ok(mut s1) = decode_standalone(&packet) else {
            continue;
        };
        let Ok(bytes) = encode_to_vec_standalone(&s1) else {
            continue;
        };
        let mut s2 = decode_standalone(&bytes).expect("our standalone output must verify");
        assert_one_entry_per_unset_item(&s1, true);
        assert_one_entry_per_unset_item(&s2, true);
        normalise(&mut s1);
        normalise(&mut s2);
        assert_eq!(s1, s2, "ST 0903 standalone round-trip mismatch");
    }

    let Ok(mut ls1) = decode(data) else {
        return;
    };

    // Strict encoder panic-freedom probe. `encode_strict_compliance`
    // exercises MissingMandatoryItem / structural guard paths that `encode_to_vec`
    // does not reach. May Err on incomplete records; must never panic.
    let _ = encode_strict_compliance(&ls1);

    // Our own standalone output verifies.
    if let Ok(standalone) = encode_to_vec_standalone(&ls1) {
        decode_standalone(&standalone).expect("our standalone output must verify");
    }

    // Round-trip: decode → encode → decode must yield an equal VmtiLs.
    // `field_errors` is excluded from PartialEq (manual impl) since
    // it's a decoder-side diagnostic, not part of the LS value.
    //
    // Tag 1 (checksum) is intentionally dropped by `encode_to_vec`
    // (the muxer handles it externally). Normalize
    // before comparing to avoid spurious round-trip failures on
    // inputs that happen to contain Tag 1. Minimal reproducer of
    // the un-normalized failure mode: `\x01\x02\x00\x11`.
    let bytes = match encode_to_vec(&ls1) {
        Ok(b) => b,
        Err(_) => return,
    };
    let mut ls2 = decode(&bytes).expect("decode-after-encode must succeed");
    assert_one_entry_per_unset_item(&ls1, false);
    assert_one_entry_per_unset_item(&ls2, false);
    normalise(&mut ls1);
    normalise(&mut ls2);
    assert_eq!(ls1, ls2, "ST 0903 round-trip mismatch");
});
