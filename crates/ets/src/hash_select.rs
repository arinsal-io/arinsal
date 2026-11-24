//! Budgeted traversal of hash tables for `select`, `match`, `match_object` and `select_count`.
//!
//! The VM drives one cycle per call of [`Table::hash_scan`] and keeps what a trapped call
//! resumes from: the slot, the count and the results so far.

use super::*;
use crate::hash::HashTableWrite;
use match_spec::{HeadKey, MatchProgram};

/// Iterations of one traversal cycle before the call traps.
// Port of MAX_SELECT_CHUNK_ITERATIONS and MAX_SELECT_COUNT_ITERATIONS in
// erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
pub const HASH_SELECT_ITERATIONS: isize = 1000;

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

/// The buckets a traversal visits.
// Port of `struct mp_info` in erts/emulator/beam/erl_db_hash.c and of analyze_pattern,
// OTP-29.1.1.
pub struct HashScanPlan {
    key_slots: Option<Vec<usize>>,
    something_can_match: bool,
}

impl HashScanPlan {
    /// Every bucket in slot order, as a trapped call resumes.
    // Port of erts/emulator/beam/erl_db_hash.c, match_traverse_continue, OTP-29.1.1.
    pub fn all_slots() -> Self {
        Self {
            key_slots: None,
            something_can_match: true,
        }
    }

    /// Whether some clause can match any object.
    pub fn something_can_match(&self) -> bool {
        self.something_can_match
    }

    /// Whether every clause names its key, so only those buckets are visited and the
    /// traversal never traps.
    pub fn key_given(&self) -> bool {
        self.key_slots.is_some()
    }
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

    /// Choose the buckets for a program's clause heads.
    // Port of erts/emulator/beam/erl_db_hash.c, analyze_pattern, OTP-29.1.1.
    pub fn hash_scan_plan(&self, program: &MatchProgram) -> HashScanPlan {
        let Storage::Hash(storage) = &self.storage else {
            return HashScanPlan {
                key_slots: None,
                something_can_match: true,
            };
        };
        let fine_locked = self.options.write_concurrency != WriteConcurrency::Disabled;
        let mut slots: Vec<usize> = Vec::new();
        let mut key_given = true;
        let mut something_can_match = false;
        for head in program.head_keys(self.options.keypos) {
            if !key_given {
                break;
            }
            match head {
                HeadKey::Variable | HeadKey::Unbound => {
                    key_given = false;
                    something_can_match = true;
                }
                HeadKey::Missing => {}
                HeadKey::Bound(key) => {
                    let hash = ets_hash(key);
                    let slot = storage.slot_index(hash >> 1);
                    let present = fine_locked
                        || storage.with_objects_hash(hash, |mut objects| {
                            objects.any(|node| {
                                node.prefix.hvalue() == (hash >> 1)
                                    && exact_eq(node.key(self.options.keypos), key)
                            })
                        });
                    if present {
                        if !slots.contains(&slot) {
                            slots.push(slot);
                        }
                        something_can_match = true;
                    }
                }
            }
        }
        HashScanPlan {
            key_slots: key_given.then_some(slots),
            something_can_match,
        }
    }

    /// Run one bounded write cycle of `match_traverse` on a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash,
    // match_traverse, next_slot_w), OTP-29.1.1.
    pub fn hash_modify_cycle(
        &mut self,
        plan: &HashScanPlan,
        program: &MatchProgram,
        operation: SelectModify,
        from: usize,
        fixated_by_me: usize,
        scheduler_reductions: u64,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let Storage::Hash(storage) = &mut self.storage else {
            return Err(EtsError::BadArg);
        };
        Self::db_select_hash_modify(
            HashTableWrite::Exclusive(storage),
            (&self.options, &self.fixed, scheduler_reductions),
            plan,
            program,
            operation,
            from,
            fixated_by_me,
        )
    }

    /// Run the write callbacks under hash stripe locks with the table read-locked.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash,
    // match_traverse, next_slot_w), OTP-29.1.1.
    pub fn hash_modify_cycle_shared(
        &self,
        plan: &HashScanPlan,
        program: &MatchProgram,
        operation: SelectModify,
        from: usize,
        fixated_by_me: usize,
        scheduler_reductions: u64,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let Storage::Hash(storage) = &self.storage else {
            return Err(EtsError::BadArg);
        };
        Self::db_select_hash_modify(
            HashTableWrite::FineLocked(storage),
            (&self.options, &self.fixed, scheduler_reductions),
            plan,
            program,
            operation,
            from,
            fixated_by_me,
        )
    }

    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash),
    // OTP-29.1.1.
    fn db_select_hash_modify(
        mut storage: HashTableWrite<'_>,
        (options, fixed, scheduler_reductions): (
            &TableOptions,
            &std::sync::atomic::AtomicUsize,
            u64,
        ),
        plan: &HashScanPlan,
        program: &MatchProgram,
        operation: SelectModify,
        from: usize,
        fixated_by_me: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        if operation == SelectModify::Replace && !program.keeps_key(options.keypos) {
            return Err(EtsError::BadArg);
        }
        let keypos = options.keypos;
        let compressed = options.compressed;
        let fixed_count = || fixed.load(AtomicOrdering::Acquire);
        let key_slots = plan.key_slots.as_deref();
        let mut runner = program.runner();
        let mut scratch = VecHeap::new();
        let (end, changed) = storage.match_traverse_write(
            from,
            key_slots,
            HASH_SELECT_ITERATIONS,
            fixed_count,
            fixated_by_me,
            |object| {
                let action = object.with_term_for_filter(keypos, |term, size| {
                    let result = runner.run_sized(term, &mut scratch, size)?;
                    let action = match (operation, result) {
                        (SelectModify::Delete, Some(result))
                            if exact_eq(result, Term::atom(global_true())) =>
                        {
                            crate::hash::HashModifyAction::Delete
                        }
                        (SelectModify::Replace, Some(result)) => {
                            let replacement =
                                StoredTerm::copy_for_table(result, compressed, keypos, 2)?;
                            crate::hash::HashModifyAction::Replace(replacement)
                        }
                        _ => crate::hash::HashModifyAction::Keep,
                    };
                    scratch.reset(1024);
                    Ok(action)
                })?;
                Ok(action)
            },
        )?;
        if end.trap_slot.is_none() && operation == SelectModify::Delete && changed != 0 {
            let hash = (std::ptr::from_ref(&storage) as u64)
                .wrapping_add(end.iterations_left as u64)
                .wrapping_add(scheduler_reductions);
            storage.shrink_after_select_delete(keypos, fixed_count() != 0, hash);
        }
        Ok((end, changed))
    }

    /// One traversal cycle: visit objects from slot `from` until the table ends or the
    /// iteration budget is spent at a bucket boundary.
    // Port of erts/emulator/beam/erl_db_hash.c, match_traverse and match_traverse_continue,
    // OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn hash_scan(
        &self,
        plan: &HashScanPlan,
        from: usize,
        iterations: isize,
        full: impl Fn() -> bool,
        visit: impl FnMut(&StoredTerm) -> Result<(), EtsError>,
    ) -> Result<HashScanEnd, EtsError> {
        let Storage::Hash(storage) = &self.storage else {
            return Err(EtsError::BadArg);
        };
        storage.match_traverse_read(from, plan.key_slots.as_deref(), iterations, full, visit)
    }

    /// `match_traverse` with `select_chunk_on_match_res` for a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c:1835-1960 (match_traverse) and :2176-2200
    // (select_chunk_on_match_res), OTP-29.1.1.
    pub fn match_traverse<H: HeapAlloc>(
        &self,
        plan: &HashScanPlan,
        program: &MatchProgram,
        from: usize,
        chunk: Chunk,
        match_list: Term,
        dst: &mut H,
    ) -> Result<(HashScanEnd, Term, usize), EtsError> {
        let Chunk {
            size: chunk,
            held: got,
        } = chunk;
        if from == usize::MAX || (chunk > 0 && got >= chunk) {
            let end = HashScanEnd {
                iterations_left: HASH_SELECT_ITERATIONS,
                trap_slot: None,
                chunk_slot: (from != usize::MAX).then_some(from),
            };
            return Ok((end, match_list, got));
        }
        let mut runner = program.runner();
        // `tb->common.compress` is tested once per table, not per object.
        let compressed = self.options.compressed;
        let held = std::cell::Cell::new(got);
        let matches = std::cell::Cell::new(match_list);
        let end = self.hash_scan(
            plan,
            from,
            HASH_SELECT_ITERATIONS,
            || chunk > 0 && held.get() >= chunk,
            |object| {
                if compressed {
                    object.with_term_for_filter(self.options.keypos, |term, size| {
                        if let Some(result) = runner.run_sized(term, dst, size)? {
                            matches.set(TermBuilder::new(dst).cons(result, matches.get()));
                            held.set(held.get() + 1);
                        }
                        Ok(())
                    })
                } else {
                    let (term, size) = object.term_uncompressed_with_size();
                    if let Some(result) = runner.run_sized(term, dst, size)? {
                        matches.set(TermBuilder::new(dst).cons(result, matches.get()));
                        held.set(held.get() + 1);
                    }
                    Ok(())
                }
            },
        )?;
        Ok((end, matches.get(), held.get()))
    }

    /// One `select_count` cycle: the objects the program selected and where the cycle ended.
    // Port of erts/emulator/beam/erl_db_hash.c, select_count_on_match_res,
    // OTP-29.1.1.
    pub fn hash_count_cycle(
        &self,
        plan: &HashScanPlan,
        program: &MatchProgram,
        from: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let true_atom = Term::atom(global_true());
        let mut scratch = VecHeap::new();
        let mut runner = program.runner();
        let mut count = 0;
        let end = self.hash_scan(
            plan,
            from,
            HASH_SELECT_ITERATIONS,
            || false,
            |object| {
                object.with_term_for_filter(self.options.keypos, |term, size| {
                    if runner
                        .run_sized(term, &mut scratch, size)?
                        .is_some_and(|value| exact_eq(value, true_atom))
                    {
                        count += 1;
                    }
                    Ok(())
                })
            },
        )?;
        Ok((end, count))
    }
}
