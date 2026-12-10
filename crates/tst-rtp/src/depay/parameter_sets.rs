//! The parameter sets a depacketizer has for its current source: the ones it
//! was given at construction and the ones the source sent in-band.
//!
//! The two are kept apart so that a change of source costs what the old
//! source sent, never what was configured: the configured sets are stored
//! once and never copied, and a change of source only drops the in-band
//! ones. (On an RTSP server's publish path the configured sets are the
//! publisher's own announcement, so a copy per SSRC change would let the
//! publisher choose the server's work per packet.)

use core::cmp::Ordering;

use tst_core::codec::VideoCodec;
use tst_core::codec::parameter_set_cache::{CacheInsert, ParameterSetCache, ParameterSetKey};

/// The sets in effect for one source: for each kind and id the body the
/// source sent in-band, else the configured one.
///
/// The sets in effect hold at most `max_bytes` together (NAL bytes, no
/// start codes; the depacketizer gives its parameter-set budget, 64 KiB or
/// `max_au_bytes` when smaller), and so do the configured sets alone; what
/// is retained is therefore at most twice `max_bytes`.
pub(super) struct ParameterSets {
    codec: VideoCodec,
    max_bytes: usize,
    /// The sets given at construction. Never changed afterwards.
    configured: ParameterSetCache,
    /// The sets the current source sent in-band.
    in_band: ParameterSetCache,
    /// Bytes of the configured sets whose key an in-band set holds too: they
    /// are retained and not in effect.
    superseded_bytes: usize,
}

impl ParameterSets {
    /// The configured sets: each parameter set of `configured` with a
    /// readable id, under that id (a later body for an id takes the earlier
    /// one's place), as far as they fit `max_bytes` together.
    pub(super) fn new<'a>(
        codec: VideoCodec,
        max_bytes: usize,
        configured: impl IntoIterator<Item = &'a [u8]>,
    ) -> Self {
        let mut sets = ParameterSetCache::new(codec, max_bytes);
        for nal in configured {
            sets.insert(nal);
        }
        Self {
            codec,
            max_bytes,
            configured: sets,
            in_band: ParameterSetCache::new(codec, max_bytes),
            superseded_bytes: 0,
        }
    }

    /// Takes the in-band parameter set `nal` (whose key is `key`) as the set
    /// in effect for its kind and id. `true` when that changed the sets in
    /// effect: a new id, or another body for an id. `false` when the same
    /// body is in effect already, and when the set would take the sets in
    /// effect past `max_bytes` (it is then not kept).
    pub(super) fn offer(&mut self, key: ParameterSetKey, nal: &[u8]) -> bool {
        let in_band = self.in_band.get(key);
        let configured_len = self.configured.get(key).map_or(0, <[u8]>::len);
        let in_effect = in_band.or_else(|| self.configured.get(key));
        if in_effect == Some(nal) {
            return false;
        }
        let bytes_in_effect = self.configured.retained_bytes() - self.superseded_bytes
            + self.in_band.retained_bytes();
        if bytes_in_effect - in_effect.map_or(0, <[u8]>::len) + nal.len() > self.max_bytes {
            return false;
        }
        let first_for_its_key = in_band.is_none();
        let kept = matches!(
            self.in_band.insert(nal),
            CacheInsert::Added | CacheInsert::Replaced
        );
        if kept && first_for_its_key {
            self.superseded_bytes += configured_len;
        }
        kept
    }

    /// Drops every in-band set: the configured sets are in effect again.
    /// Costs what the in-band sets hold, nothing for the configured ones.
    pub(super) fn forget_in_band(&mut self) {
        self.in_band = ParameterSetCache::new(self.codec, self.max_bytes);
        self.superseded_bytes = 0;
    }

    /// The sets in effect with their keys, in decoding order (VPS, SPS,
    /// PPS, each kind by ascending id).
    pub(super) fn iter(&self) -> impl Iterator<Item = (ParameterSetKey, &[u8])> {
        let mut configured = self
            .configured
            .keys()
            .zip(self.configured.iter())
            .peekable();
        let mut in_band = self.in_band.keys().zip(self.in_band.iter()).peekable();
        core::iter::from_fn(move || match (configured.peek(), in_band.peek()) {
            (Some((c, _)), Some((i, _))) => match c.cmp(i) {
                Ordering::Less => configured.next(),
                Ordering::Greater => in_band.next(),
                Ordering::Equal => {
                    configured.next();
                    in_band.next()
                }
            },
            (Some(_), None) => configured.next(),
            (None, _) => in_band.next(),
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tst_core::codec::parameter_set_cache::parameter_set_key;

    use super::*;

    /// An H.264 SPS (`pps == false`) or PPS with the given id (0 to 2), then
    /// `len` bytes of `fill`.
    fn set(pps: bool, id: u8, len: usize, fill: u8) -> Vec<u8> {
        // ue(v) of 0, 1, 2 and a stop bit, left-aligned in one byte.
        let id_byte = [0xC0, 0x50, 0x70][usize::from(id)];
        let mut nal = if pps {
            vec![0x68, id_byte]
        } else {
            vec![0x67, 0x42, 0x00, 0x1E, id_byte]
        };
        nal.resize(nal.len() + len, fill);
        nal
    }

    fn any_set() -> impl Strategy<Value = Vec<u8>> {
        (any::<bool>(), 0u8..3, 0usize..12, 1u8..4)
            .prop_map(|(pps, id, len, fill)| set(pps, id, len, fill))
    }

    #[derive(Debug, Clone)]
    enum Step {
        Offer(Vec<u8>),
        NewSource,
    }

    fn any_step() -> impl Strategy<Value = Step> {
        prop_oneof![
            8 => any_set().prop_map(Step::Offer),
            1 => Just(Step::NewSource),
        ]
    }

    fn pairs(cache: &ParameterSetCache) -> Vec<(ParameterSetKey, Vec<u8>)> {
        cache.keys().zip(cache.iter().map(<[u8]>::to_vec)).collect()
    }

    proptest! {
        /// Keeping the in-band sets apart is not observable: the sets in
        /// effect, and whether an in-band set changed them, are those of one
        /// cache that starts as a copy of the configured sets and is put
        /// back to such a copy at every change of source.
        #[test]
        fn the_sets_in_effect_are_those_of_one_cache_reset_to_a_copy(
            configured in proptest::collection::vec(any_set(), 0..6),
            max_bytes in 8usize..48,
            steps in proptest::collection::vec(any_step(), 0..40),
        ) {
            let mut one_cache = ParameterSetCache::new(VideoCodec::H264, max_bytes);
            for nal in &configured {
                one_cache.insert(nal);
            }
            let copy = one_cache.clone();
            let mut sets = ParameterSets::new(
                VideoCodec::H264,
                max_bytes,
                configured.iter().map(Vec::as_slice),
            );
            for step in steps {
                match step {
                    Step::Offer(nal) => {
                        let key = parameter_set_key(VideoCodec::H264, &nal).expect("a keyed set");
                        let changed = matches!(
                            one_cache.insert(&nal),
                            CacheInsert::Added | CacheInsert::Replaced
                        );
                        prop_assert_eq!(sets.offer(key, &nal), changed);
                    }
                    Step::NewSource => {
                        one_cache = copy.clone();
                        sets.forget_in_band();
                    }
                }
                let in_effect: Vec<_> = sets.iter().map(|(k, nal)| (k, nal.to_vec())).collect();
                prop_assert_eq!(&in_effect, &pairs(&one_cache));
                // Each of the two stores stays inside the budget.
                prop_assert!(sets.in_band.retained_bytes() <= max_bytes);
                prop_assert!(sets.configured.retained_bytes() <= max_bytes);
            }
        }
    }

    #[test]
    fn an_in_band_set_takes_precedence_and_keeps_decoding_order() {
        let sps0 = set(false, 0, 0, 0);
        let pps0 = set(true, 0, 1, 1);
        let pps2 = set(true, 2, 1, 1);
        let mut sets = ParameterSets::new(
            VideoCodec::H264,
            64,
            [sps0.as_slice(), pps0.as_slice(), pps2.as_slice()],
        );
        let other_pps0 = set(true, 0, 1, 2);
        let pps1 = set(true, 1, 1, 1);
        for nal in [&pps1, &other_pps0] {
            let key = parameter_set_key(VideoCodec::H264, nal).unwrap();
            assert!(sets.offer(key, nal));
        }
        let in_effect: Vec<&[u8]> = sets.iter().map(|(_, nal)| nal).collect();
        assert_eq!(in_effect, [&sps0[..], &other_pps0, &pps1, &pps2]);

        sets.forget_in_band();
        let in_effect: Vec<&[u8]> = sets.iter().map(|(_, nal)| nal).collect();
        assert_eq!(in_effect, [&sps0[..], &pps0, &pps2]);
    }
}
