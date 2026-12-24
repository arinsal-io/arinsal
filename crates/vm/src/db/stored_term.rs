//! Copying of an object into and out of a table: the StoredTerm of a row.
//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::dbterm;
use super::flxctr::FlxCtr;
use super::{DbTerm, Prefix, StoredTerm};
use super::{EtsError, db_element_size};
use arinsal_term::raw::Tuple;
use arinsal_term::{
    HeapAlloc, HeapFactory, ProcessHeapHandle, Term, TermBuilder, copy_term, exact_eq,
};

impl StoredTerm {
    /// `db_store_term` of a new term: charged to `counters` as `erts_db_alloc(DB_TERM, tb, ..)`,
    /// or not at all (`tb == NULL`) when the caller adds the size at the put.
    pub(super) fn copy_for_table<P: Prefix>(
        counters: Option<&FlxCtr>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) -> DbTerm<P> {
        let mut fresh = None;
        Self::store_term(counters, None, &mut fresh, term, compressed, keypos);
        fresh.expect("new DbTerm")
    }

    /// `db_store_term(tb, old, ..)`: the old block is reallocated in place and the table counter
    /// follows by `erts_db_realloc`.
    pub(super) fn replace_from_input<P: Prefix>(
        counters: &FlxCtr,
        old: &mut DbTerm<P>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) {
        Self::store_term(
            Some(counters),
            Some(old),
            &mut None,
            term,
            compressed,
            keypos,
        )
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_store_term, db_store_term_comp), OTP-29.1.1.
    pub(super) fn store_term<P: Prefix>(
        counters: Option<&FlxCtr>,
        old: Option<&mut DbTerm<P>>,
        fresh: &mut Option<DbTerm<P>>,
        term: Term,
        compressed: bool,
        keypos: usize,
    ) {
        if compressed {
            let expanded_words = arinsal_term::size_object(term);
            dbterm::store_term_comp(old, fresh, term, keypos, expanded_words, counters);
        } else {
            dbterm::store_term(old, fresh, term, counters);
        }
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_eq_comp), OTP-29.1.1.
    pub(in crate::db) fn exact_eq_input(&self, other: Term, keypos: usize, offset: usize) -> bool {
        if !self.is_compressed() {
            return exact_eq(self.term(), other);
        }
        let temporary = dbterm::TmpDbTerm::new(self, keypos, offset).expect("live compressed row");
        exact_eq(temporary.dbterm().term(), other)
    }

    pub(super) fn exact_eq_stored(&self, other: &StoredTerm, keypos: usize, offset: usize) -> bool {
        if !other.is_compressed() {
            return self.exact_eq_input(other.term(), keypos, offset);
        }
        let temporary = dbterm::TmpDbTerm::new(other, keypos, offset).expect("live compressed row");
        self.exact_eq_input(temporary.dbterm().term(), keypos, offset)
    }

    pub(super) fn arity(&self) -> usize {
        arinsal_term::erl_term::tuple_arity(self.term()).unwrap_or(0)
    }

    pub(super) fn tuple_element(&self, index: usize) -> Option<Term> {
        Tuple::try_from(self.term()).ok()?.get(index)
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_copy_element_from_ets), OTP-29.1.1.
    pub(in crate::db) fn copy_element_out(
        &self,
        index: usize,
        offset: usize,
        dst: &mut ProcessHeapHandle<'_>,
    ) -> Result<Term, EtsError> {
        let tuple =
            arinsal_term::raw::Tuple::try_from(self.term()).map_err(|_| EtsError::BadArg)?;
        let element = tuple.get(index).ok_or(EtsError::BadArg)?;
        if self.is_compressed() {
            if self.is_encoded_element(index) {
                // `erts_factory_proc_prealloc_init(&factory, p, sz)`, `erts_decode_ext_ets` and
                // `erts_factory_close` (`extra` is 0 here).
                let size = self.decoded_element_words(index, offset)?;
                let mut factory = HeapFactory::proc_prealloc_init(dst.0, size);
                let copy = self.decode_element(index, offset, &mut factory);
                factory.erts_factory_close();
                return copy;
            }
            return Ok(copy_term(element, dst));
        }
        if !element.is_pointer() || element.is_literal() {
            return Ok(element);
        }
        let words = self.words();
        let start = ((element.tagged_word() & !7) as usize - words.as_ptr() as usize) / 8;
        let size = db_element_size(self, element, tuple.elements().skip(index + 1));
        Ok(arinsal_term::copy_shallow(
            element,
            &words[start..][..size],
            dst,
        ))
    }

    /// `HAlloc(p, size)` followed by `db_copy_object_from_ets` on the block.
    // Port of erts/emulator/beam/erl_db_util.h (db_copy_object_from_ets), OTP-29.1.1.
    pub(super) fn copy_out<H: arinsal_term::HeapWithOffHeap>(
        &self,
        keypos: usize,
        offset: usize,
        dst: &mut H,
    ) -> Result<Term, EtsError> {
        let hp = dst.alloc_halloc(self.alloc_words());
        self.db_copy_object_from_ets(keypos, offset, hp, dst)
            .0
            .map_err(|_| EtsError::BadArg)
    }

    pub(in crate::db) fn refc_binaries<H: HeapAlloc>(&self, dst: &mut H) -> Vec<Term> {
        // Port of erts/emulator/beam/erl_bif_info.c (`erts_bld_bin_list`),
        // OTP-29.1.1: report each BinRef from this DbTerm's first_oh chain.
        let mut terms = Vec::new();
        self.for_each_binary(|address, size, refc| {
            let mut builder = TermBuilder::new(dst);
            let address = builder.int_from_i128(address as i128);
            let size = builder.int_from_i128(size as i128);
            let refc = builder.int_from_i128(refc as i128);
            terms.push(builder.tuple3(address, size, refc));
        });
        terms
    }

    /// Run a match operation while a compressed row's decoded tuple is resident in `temp_alloc`.
    // Port of `db_alloc_tmp_uncompressed` / `db_free_tmp_uncompressed` in erl_db_util.c,
    // OTP-29.1.1: keep the independent temporary tuple and its off-heap chain alive through
    // matching, then release both before advancing to the next row.
    pub(super) fn with_term_for_filter<R>(
        &self,
        keypos: usize,
        offset: usize,
        run: impl FnOnce(Term) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        if !self.is_compressed() {
            return run(self.term());
        }
        let temporary = dbterm::TmpDbTerm::new(self, keypos, offset)?;
        run(temporary.dbterm().term())
    }
}
