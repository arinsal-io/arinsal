//! Port of erts/emulator/beam/erl_map.c (flatmap construction), OTP-29.1.1.
use super::TermBuilder;
use crate::{HeapAlloc, MAP_HEADER_FLATMAP, Term, TermError, exact_eq, flat_key_cmp};

impl<'a, H: HeapAlloc + ?Sized> TermBuilder<'a, H> {
    /// Construct a sorted flatmap; last duplicate key wins.
    pub fn flatmap_from_pairs(&mut self, pairs: &[(Term, Term)]) -> Result<Term, TermError> {
        let mut random = || crate::erts_sched_local_random_no_scheduler(0);
        self.flatmap_from_pairs_with_random(pairs, &mut random)
    }

    /// [`flatmap_from_pairs`] using the scheduler random source of the calling erts path.
    pub fn flatmap_from_pairs_with_random(
        &mut self,
        pairs: &[(Term, Term)],
        random: &mut impl FnMut() -> u32,
    ) -> Result<Term, TermError> {
        if pairs.is_empty() {
            return Ok(crate::global_empty_map());
        }
        // Port of erts/emulator/beam/erl_utils.h:267 (erts_cmp_flatmap_keys), OTP-29.1.1.
        let mut sorted: Vec<_> = pairs.iter().copied().enumerate().collect();
        sorted.sort_by(|a, b| flat_key_cmp(a.1.0, b.1.0).cmp(&0).then(a.0.cmp(&b.0)));
        let mut unique: Vec<(Term, Term)> = Vec::with_capacity(sorted.len());
        for (_, pair) in sorted {
            if unique.last().is_some_and(|prior| exact_eq(prior.0, pair.0)) {
                *unique.last_mut().unwrap() = pair;
            } else {
                unique.push(pair);
            }
        }
        if unique.len() > 32 {
            return Ok(crate::hamt::build_hamt_from_unique_with_random(
                &unique, self.heap, random,
            ));
        }
        let keys = self.tuple(&unique.iter().map(|p| p.0).collect::<Vec<_>>());
        let values: Vec<Term> = unique.iter().map(|p| p.1).collect();
        Ok(self.flatmap_with_key_tuple(keys, &values))
    }
    /// Construct the map of a decoded `MAP_EXT`: the pairs come in stream order, are sorted by
    /// key, and a repeated key is an error.
    // Port of erts/emulator/beam/external.c:5047-5060, 5428-5445 (dec_term maps: the keys are
    // sorted and a duplicate fails the decode), OTP-29.1.1.
    pub fn map_from_decoded_pairs(
        &mut self,
        pairs: &mut [(Term, Term)],
    ) -> Result<Term, TermError> {
        let mut random = || crate::erts_sched_local_random_no_scheduler(0);
        self.map_from_decoded_pairs_with_random(pairs, &mut random)
    }

    /// [`map_from_decoded_pairs`] using the scheduler random source of the calling erts path.
    pub fn map_from_decoded_pairs_with_random(
        &mut self,
        pairs: &mut [(Term, Term)],
        random: &mut impl FnMut() -> u32,
    ) -> Result<Term, TermError> {
        if pairs.is_empty() {
            return Ok(crate::global_empty_map());
        }
        pairs.sort_by(|a, b| flat_key_cmp(a.0, b.0).cmp(&0));
        if pairs.windows(2).any(|pair| exact_eq(pair[0].0, pair[1].0)) {
            return Err(TermError::BadArg);
        }
        if pairs.len() > 32 {
            return Ok(crate::hamt::build_hamt_from_unique_with_random(
                pairs, self.heap, random,
            ));
        }
        let keys: Vec<Term> = pairs.iter().map(|pair| pair.0).collect();
        let values: Vec<Term> = pairs.iter().map(|pair| pair.1).collect();
        self.flatmap_from_sorted_arrays(&keys, &values)
    }
    /// Construct a flatmap that shares a sorted key tuple, allocating its header and values.
    ///
    /// Port of erts/emulator/beam/beam_common.c:2203-2283 (`erts_gc_update_map_exact`), OTP-29.1.1.
    pub fn flatmap_with_key_tuple(&mut self, keys: Term, values: &[Term]) -> Term {
        self.flatmap_with_key_tuple_x(keys, values.iter().copied(), 0)
    }

    fn flatmap_with_key_tuple_x(
        &mut self,
        keys: Term,
        values: impl ExactSizeIterator<Item = Term>,
        extra: usize,
    ) -> Term {
        let size = values.len();
        debug_assert_eq!(keys.classify(), crate::TermKind::Tuple);
        debug_assert_eq!(
            keys.header().map(|header| (header >> 6) as usize),
            Some(size)
        );
        debug_assert!(size <= 32);
        if size == 0 {
            return crate::global_empty_map();
        }
        let mut block = self.reserve_boxed_words(3 + size, extra);
        block.write_header(MAP_HEADER_FLATMAP);
        block.write_header(size as u64);
        block.write_term(keys);
        for value in values {
            block.write_term(value);
        }
        block.finish()
    }
    /// Construct a flatmap from evaluated keys, sorting the owned key tuple in place.
    ///
    /// `keys` must be the fresh tuple produced while evaluating the map expression, or a constant
    /// one in order; OTP sorts the tuple and the map values together in its `matchMkFlatMap`
    /// instruction. A new heap fragment gets room for `extra` more words (`HAllocX`).
    // Port of erts/emulator/beam/erl_map.c:3218-3252 (erts_usort_flatmap), OTP-29.1.1.
    pub fn flatmap_with_key_tuple_usort(
        &mut self,
        keys: Term,
        values: impl ExactSizeIterator<Item = Term>,
        extra: usize,
    ) -> Term {
        let is_empty = values.len() == 0;
        let map = self.flatmap_with_key_tuple_x(keys, values, extra);
        if !is_empty {
            crate::raw::usort_flatmap_in_place(map);
        }
        map
    }
    /// Build a decoded flatmap from already sorted, distinct key and value arrays.
    ///
    /// The key tuple and map share one reservation, as `erts_map_from_ks_and_vs` does.
    pub fn flatmap_from_sorted_arrays(
        &mut self,
        keys: &[Term],
        values: &[Term],
    ) -> Result<Term, TermError> {
        if keys.len() != values.len() || keys.is_empty() || keys.len() > 32 {
            return Err(TermError::BadArg);
        }
        let size = keys.len();
        let words = size
            .checked_mul(2)
            .and_then(|words| words.checked_add(4))
            .ok_or(TermError::SystemLimit)?;
        let mut block = self.reserve_boxed_words(words, 0);
        block.write_header((size as u64) << 6);
        for key in keys {
            block.write_term(*key);
        }
        let key_tuple = block.term_at(0);
        block.write_header(MAP_HEADER_FLATMAP);
        block.write_header(size as u64);
        block.write_term(key_tuple);
        for value in values {
            block.write_term(*value);
        }
        Ok(block.finish_at(size + 1))
    }

    /// Build a flatmap from key and value arrays, sorting the reserved flatmap in place;
    /// `Err` for a duplicate key.
    ///
    /// Port of erts/emulator/beam/erl_map.c:673 (`erts_map_from_ks_and_vs`) and :3187
    /// (`erts_validate_and_sort_flatmap`), OTP-29.1.1.
    pub fn flatmap_from_arrays(
        &mut self,
        keys: &[Term],
        values: &[Term],
    ) -> Result<Term, TermError> {
        if keys.len() != values.len() || keys.is_empty() || keys.len() > 32 {
            return Err(TermError::BadArg);
        }
        let size = keys.len();
        let words = size
            .checked_mul(2)
            .and_then(|words| words.checked_add(4))
            .ok_or(TermError::SystemLimit)?;
        let mut block = self.reserve_boxed_words(words, 0);
        block.write_header((size as u64) << 6);
        for key in keys {
            block.write_term(*key);
        }
        let key_tuple = block.term_at(0);
        block.write_header(MAP_HEADER_FLATMAP);
        block.write_header(size as u64);
        block.write_term(key_tuple);
        for value in values {
            block.write_term(*value);
        }

        let map = block.finish_at(size + 1);
        if !crate::raw::validate_and_sort_flatmap(map) {
            return Err(TermError::BadArg);
        }
        Ok(map)
    }
}
