//! Fuzz target — decode panic-freedom + decode → encode → decode
//! round-trip for `klv::st0903::decode`.
//!
//! `decode` may return `Err` on any input, but must not panic. For
//! inputs that decode successfully, `encode_to_vec` followed by a
//! second `decode` must yield an equal `VmtiLs` (modulo Tag 1
//! checksum, which `encode_to_vec` intentionally drops — the muxer
//! handles it externally). The standalone decoders get the same input,
//! and what `encode_to_vec_standalone` writes must pass
//! `decode_standalone`.

#![no_main]
use libfuzzer_sys::fuzz_target;
use tst_core::klv::ImapbSpecial;
use tst_core::klv::st0903::{
    VTargetPack, VmtiLs, decode, decode_standalone, decode_standalone_strict, decode_strict,
    encode_strict_compliance, encode_to_vec, encode_to_vec_standalone,
};

/// The rule a decode keeps for the two lists, at the top level and in each
/// pack: a tag has at most one entry across `imapb_specials` and
/// `zero_length_tags`, and none beside a set field. It is what lets the
/// round trip below compare the lists in tag order.
fn assert_one_entry_per_unset_item(ls: &VmtiLs) {
    entries_are_single_and_unset(&ls.imapb_specials, &ls.zero_length_tags, |tag| {
        top_level_is_set(ls, tag)
    });
    for t in &ls.targets {
        entries_are_single_and_unset(&t.imapb_specials, &t.zero_length_tags, |tag| {
            pack_item_is_set(t, tag)
        });
    }
}

fn entries_are_single_and_unset(
    specials: &[(u32, ImapbSpecial)],
    zero_length_tags: &[u32],
    is_set: impl Fn(u32) -> bool,
) {
    let mut seen = std::collections::BTreeSet::new();
    for tag in specials
        .iter()
        .map(|e| e.0)
        .chain(zero_length_tags.iter().copied())
    {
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

fuzz_target!(|data: &[u8]| {
    // Lenient + strict decoders: panic-freedom probe (preserves
    // pre-Phase-6 coverage on decode_strict).
    let _ = decode_strict(data);
    let _ = decode_standalone(data);
    let _ = decode_standalone_strict(data);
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
    // A decode lists the kept specials and zero-length items in wire order
    // and the encoder writes the items in tag order. Once both records are
    // shown to keep the rule above, the lists are compared in tag order.
    assert_one_entry_per_unset_item(&ls1);
    assert_one_entry_per_unset_item(&ls2);
    for ls in [&mut ls1, &mut ls2] {
        ls.checksum = None;
        ls.imapb_specials.sort_by_key(|e| e.0);
        ls.zero_length_tags.sort_unstable();
        for t in &mut ls.targets {
            t.imapb_specials.sort_by_key(|e| e.0);
            t.zero_length_tags.sort_unstable();
        }
    }
    assert_eq!(ls1, ls2, "ST 0903 round-trip mismatch");
});
