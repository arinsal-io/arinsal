//! Budgeted traversal of hash tables for `select`, `match`, `match_object` and `select_count`.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
//!
//! The VM drives one cycle per call of [`Table::hash_scan`] and keeps what a trapped call
//! resumes from: the slot, the count and the results so far.

use super::*;
use crate::hash::{HashNode, HashTableWrite};
use crate::raw::hash_table::uncompressed_dbterm_tuple;
use match_spec::{HeadKey, MatchProgram};
use smallvec::SmallVec;

/// Iterations of one traversal cycle before the call traps.
// Port of MAX_SELECT_CHUNK_ITERATIONS and MAX_SELECT_COUNT_ITERATIONS in
// erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
pub const HASH_SELECT_ITERATIONS: isize = 1000;

// Port of erts/emulator/beam/erl_db_hash.c:2176 (select_chunk_on_match_res), OTP-29.1.1.
#[inline(always)]
fn select_chunk_on_match_res<H: HeapAlloc>(
    result: Option<Term>,
    dst: &mut H,
    matches: &std::cell::Cell<Term>,
    held: &std::cell::Cell<usize>,
) {
    if let Some(result) = result {
        matches.set(TermBuilder::new(dst).cons(result, matches.get()));
        held.set(held.get() + 1);
    }
}

/// The chunk of a chunked `select`: its size and how many results the call holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// Results a page holds; zero for a call that returns every result.
    pub size: usize,
    /// Results held before the cycle.
    pub held: usize,
}

/// The write operation performed by one ETS match traversal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectModify {
    /// Remove objects whose match result is `true`.
    Delete,
    /// Replace objects whose match result is a value, preserving their key.
    Replace,
}

/// How much of a traversal another process may change underneath it.
// Port of `enum DbIterSafety` in erts/emulator/beam/erl_db.h and of ITERATION_SAFETY in
// erl_db.c, OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IterSafety {
    /// Fine-grained locks: writers run during the cycle.
    Unsafe,
    /// The table lock keeps writers out of one cycle.
    SafeLocked,
    /// Only the calling process can write.
    Safe,
}

// Port of erts/emulator/beam/erl_db_hash.c (mp_info, analyze_pattern), OTP-29.1.1.
// A variable key discards the prefound buckets. With bound keys, an empty list
// means none of the clauses can match. The bucket index addresses the chain head.
fn analyze_pattern(
    storage: &HashStorage,
    keypos: usize,
    program: &MatchProgram,
) -> Option<SmallVec<[usize; 10]>> {
    let mut slots = SmallVec::new();
    for head in program.head_keys(keypos) {
        match head {
            HeadKey::Variable | HeadKey::Unbound => return None,
            HeadKey::Missing => {}
            HeadKey::Bound(key) => {
                if let Some(slot) = storage.prefound_slot(keypos, key)
                    && !slots.contains(&slot)
                {
                    slots.push(slot);
                }
            }
        }
    }
    Some(slots)
}

/// Where one traversal cycle ended.
pub struct HashScanEnd {
    /// Iterations left of the budget; below zero when the last bucket ran past it.
    pub iterations_left: isize,
    /// The slot a trapped call resumes from, or `None` when the table is exhausted or a
    /// chunk filled.
    pub trap_slot: Option<usize>,
    /// The slot after the bucket in which a chunk filled, or `None` when the table is
    /// exhausted or the call trapped.
    pub chunk_slot: Option<usize>,
}

/// Results of earlier cycles of a trapped `select`: terms on the calling process' heap, which
/// the collector treats as roots of the trapped call while it waits.
// Port of the match_list a trapped call carries in its continuation (erl_db_hash.c,
// select_chunk_on_trap), OTP-29.1.1: the partial list is a term of the process heap, copied
// once from the table.
pub struct SavedMatches {
    terms: Vec<Term>,
}

impl SavedMatches {
    /// No results yet.
    pub fn new() -> Self {
        Self { terms: Vec::new() }
    }

    /// Keep the results of a cycle, oldest first. They are already on the process heap.
    pub fn extend(&mut self, results: &[Term]) -> Result<(), EtsError> {
        self.terms.extend_from_slice(results);
        Ok(())
    }

    /// Whether no result was kept.
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// How many results were kept.
    pub fn len(&self) -> usize {
        self.terms.len()
    }

    /// The saved results, oldest first.
    pub fn into_terms(self) -> Vec<Term> {
        self.terms
    }

    /// The saved results, oldest first.
    pub fn terms(&self) -> &[Term] {
        &self.terms
    }

    /// The saved results as collector roots.
    pub fn roots_mut(&mut self) -> &mut [Term] {
        &mut self.terms
    }
}

impl Default for SavedMatches {
    fn default() -> Self {
        Self::new()
    }
}

impl Table {
    /// Whether the table is a hash table (set, bag or duplicate_bag).
    pub fn is_hash(&self) -> bool {
        matches!(self.storage, Storage::Hash(_))
    }

    /// How safe a traversal by `caller` is without a fixation.
    // Port of erts/emulator/beam/erl_db.c (ITERATION_SAFETY, ONLY_WRITER), OTP-29.1.1.
    pub fn iteration_safety(&self, caller: Term) -> IterSafety {
        let only_writer =
            self.options.protection != Protection::Public && exact_eq(self.options.owner, caller);
        if !self.is_hash() || only_writer {
            IterSafety::Safe
        } else if self.options.write_concurrency != WriteConcurrency::Disabled {
            IterSafety::Unsafe
        } else {
            IterSafety::SafeLocked
        }
    }

    /// Run one bounded write cycle of `match_traverse` on a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash,
    // match_traverse, next_slot_w), OTP-29.1.1.
    pub fn hash_modify_cycle(
        &mut self,
        program: &MatchProgram,
        operation: SelectModify,
        from: Option<usize>,
        fixated_by_me: usize,
        scheduler_reductions: u64,
        prior_matches: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let Storage::Hash(storage) = &mut self.storage else {
            return Err(EtsError::BadArg);
        };
        Self::db_select_hash_modify(
            HashTableWrite::Exclusive(storage),
            (&self.options, &self.fixed, scheduler_reductions),
            program,
            operation,
            from,
            fixated_by_me,
            prior_matches,
        )
    }
}

impl crate::TableReadGuard<'_, Table> {
    /// Run the write callbacks under hash stripe locks with the table read-locked.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash,
    // match_traverse, next_slot_w), OTP-29.1.1.
    pub fn hash_modify_cycle_shared(
        &self,
        program: &MatchProgram,
        operation: SelectModify,
        from: Option<usize>,
        fixated_by_me: usize,
        scheduler_reductions: u64,
        prior_matches: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let Storage::Hash(storage) = &self.storage else {
            return Err(EtsError::BadArg);
        };
        Table::db_select_hash_modify(
            HashTableWrite::FineLocked(storage, self.hash_resize_state()),
            (&self.options, &self.fixed, scheduler_reductions),
            program,
            operation,
            from,
            fixated_by_me,
            prior_matches,
        )
    }
}

impl Table {
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash),
    // OTP-29.1.1.
    fn db_select_hash_modify(
        mut storage: HashTableWrite<'_>,
        (options, fixed, scheduler_reductions): (
            &TableOptions,
            &std::sync::atomic::AtomicUsize,
            u64,
        ),
        program: &MatchProgram,
        operation: SelectModify,
        from: Option<usize>,
        fixated_by_me: usize,
        prior_matches: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        if from.is_none()
            && operation == SelectModify::Replace
            && !program.keeps_key(options.keypos)
        {
            return Err(EtsError::BadArg);
        }
        let keypos = options.keypos;
        let compressed = options.compressed;
        let fixed_count = || fixed.load(AtomicOrdering::Acquire);
        let slots = if from.is_none() {
            analyze_pattern(storage.as_ref(), keypos, program)
        } else {
            None
        };
        let mut runner = program.runner();
        let true_atom = Term::atom(global_true());
        let (end, changed) = storage.match_traverse_write(
            from.unwrap_or(0),
            slots.as_deref(),
            HASH_SELECT_ITERATIONS,
            fixed_count,
            fixated_by_me,
            |object| {
                object.with_term_for_filter(keypos, |term, _| {
                    runner.run_temporary(term, |result| {
                        Ok(match (operation, result) {
                            (SelectModify::Delete, Some(result)) if result == true_atom => {
                                crate::hash::HashModifyAction::Delete
                            }
                            (SelectModify::Replace, Some(result)) => {
                                let replacement =
                                    StoredTerm::copy_for_table(result, compressed, keypos, 2)?;
                                crate::hash::HashModifyAction::Replace(replacement)
                            }
                            _ => crate::hash::HashModifyAction::Keep,
                        })
                    })
                })
            },
        )?;
        if end.trap_slot.is_none()
            && operation == SelectModify::Delete
            && (prior_matches != 0 || changed != 0)
        {
            let hash = (std::ptr::from_ref(&storage) as u64)
                .wrapping_add(end.iterations_left as u64)
                .wrapping_add(scheduler_reductions);
            storage.shrink_after_select_delete(keypos, fixed, hash);
        }
        Ok((end, changed))
    }

    /// One traversal cycle: visit objects from slot `from` until the table ends or the
    /// iteration budget is spent at a bucket boundary.
    // Port of erts/emulator/beam/erl_db_hash.c, match_traverse and match_traverse_continue,
    // OTP-29.1.1.
    #[inline(always)]
    fn hash_scan(
        &self,
        program: &MatchProgram,
        from: Option<usize>,
        iterations: isize,
        full: impl Fn() -> bool,
        visit: impl FnMut(&HashNode) -> Result<(), EtsError>,
    ) -> Result<HashScanEnd, EtsError> {
        let Storage::Hash(storage) = &self.storage else {
            return Err(EtsError::BadArg);
        };
        let slots = if from.is_none() {
            analyze_pattern(storage, self.options.keypos, program)
        } else {
            None
        };
        storage.match_traverse_read(from.unwrap_or(0), slots.as_deref(), iterations, full, visit)
    }

    /// `match_traverse` with `select_chunk_on_match_res` for a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c:1835-1960 (match_traverse) and :2176-2200
    // (select_chunk_on_match_res), OTP-29.1.1.
    pub fn db_select_hash<H: HeapAlloc>(
        &self,
        program: &MatchProgram,
        from: Option<usize>,
        chunk: Chunk,
        match_list: Term,
        dst: &mut H,
    ) -> Result<(HashScanEnd, Term, usize), EtsError> {
        self.db_select_hash_with_context(
            program,
            from,
            chunk,
            match_list,
            dst,
            &match_spec::EmptyContext,
        )
    }

    pub(crate) fn db_select_hash_with_context<H: HeapAlloc, C: match_spec::MatchContext>(
        &self,
        program: &MatchProgram,
        from: Option<usize>,
        chunk: Chunk,
        match_list: Term,
        dst: &mut H,
        context: &C,
    ) -> Result<(HashScanEnd, Term, usize), EtsError> {
        let Chunk {
            size: chunk,
            held: got,
        } = chunk;
        if from == Some(usize::MAX) || (chunk > 0 && got >= chunk) {
            let end = HashScanEnd {
                iterations_left: HASH_SELECT_ITERATIONS,
                trap_slot: None,
                chunk_slot: from.filter(|&slot| slot != usize::MAX),
            };
            return Ok((end, match_list, got));
        }
        let mut runner = program.runner();
        let compressed = self.options.compressed;
        let keypos = self.options.keypos;
        let held = std::cell::Cell::new(got);
        let matches = std::cell::Cell::new(match_list);
        let end = self.hash_scan(
            program,
            from,
            HASH_SELECT_ITERATIONS,
            || chunk > 0 && held.get() >= chunk,
            |object| {
                if compressed {
                    return object.with_term_for_filter(keypos, |term, stored| {
                        let result =
                            runner.run_with_context_sized(term, dst, context, stored, None)?;
                        select_chunk_on_match_res(result, dst, &matches, &held);
                        Ok(())
                    });
                }
                let result = runner.run_with_context_sized(
                    uncompressed_dbterm_tuple(object),
                    dst,
                    context,
                    Some(&object.data),
                    None,
                )?;
                select_chunk_on_match_res(result, dst, &matches, &held);
                Ok(())
            },
        )?;
        Ok((end, matches.get(), held.get()))
    }

    /// One `select_count` cycle: the objects the program selected and where the cycle ended.
    // Port of erts/emulator/beam/erl_db_hash.c, select_count_on_match_res,
    // OTP-29.1.1.
    pub fn db_select_count_hash(
        &self,
        program: &MatchProgram,
        from: Option<usize>,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        self.db_select_count_hash_budget(program, from, HASH_SELECT_ITERATIONS)
    }

    pub(crate) fn db_select_count_hash_budget(
        &self,
        program: &MatchProgram,
        from: Option<usize>,
        budget: isize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let true_atom = Term::atom(global_true());
        let mut runner = program.runner();
        let mut count = 0;
        let end = self.hash_scan(
            program,
            from,
            budget,
            || false,
            |object| {
                let on_match = |result| {
                    count += usize::from(result == Some(true_atom));
                    Ok(())
                };
                if self.options.compressed {
                    object.with_term_for_filter(self.options.keypos, |term, _| {
                        runner.run_temporary(term, on_match)
                    })
                } else {
                    runner.run_temporary(uncompressed_dbterm_tuple(object), on_match)
                }
            },
        )?;
        Ok((end, count))
    }
}
