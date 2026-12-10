//! Budgeted traversal of hash tables for `select`, `match`, `match_object` and `select_count`.
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
//!
//! The VM drives one cycle per call of `db_select_hash` and keeps what a trapped call
//! resumes from: the slot, the count and the results so far.

use super::*;
use crate::db::hash::{HashNode, HashTableWrite};
use crate::db::raw::hash_table::uncompressed_dbterm_tuple;
use match_spec::{HeadKey, MatchProgram};
use smallvec::SmallVec;

/// Iterations of one traversal cycle before the call traps.
// Port of MAX_SELECT_CHUNK_ITERATIONS and MAX_SELECT_COUNT_ITERATIONS in
// erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.
pub const HASH_SELECT_ITERATIONS: isize = 1000;

// Port of erts/emulator/beam/erl_db_hash.c:2176 (select_chunk_on_match_res), OTP-29.1.1.
#[inline(always)]
fn select_chunk_on_match_res(
    result: Option<Term>,
    c_p: &mut crate::CP<'_>,
    matches: &std::cell::Cell<Term>,
    held: &std::cell::Cell<usize>,
) {
    if let Some(result) = result {
        matches.set(
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(c_p.heap_mut()))
                .cons(result, matches.get()),
        );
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

impl TableReadGuard<'_> {
    /// How safe a traversal by `caller` is without a fixation.
    // Port of erts/emulator/beam/erl_db.c (ITERATION_SAFETY, ONLY_WRITER), OTP-29.1.1.
    pub fn iteration_safety(&self, caller: Term) -> IterSafety {
        let only_writer = self.protection() != Protection::Public && exact_eq(self.owner(), caller);
        if !self.db_table().is_hash_table() || only_writer {
            IterSafety::Safe
        } else if self.db_table().is_fine_locked() {
            IterSafety::Unsafe
        } else {
            IterSafety::SafeLocked
        }
    }
}

impl TableWriteGuard<'_> {
    /// Run one bounded write cycle of `match_traverse` on a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash,
    // match_traverse, next_slot_w), OTP-29.1.1.
    fn hash_modify_cycle(
        &mut self,
        matcher: (&mut crate::CP<'_>, &MatchProgram),
        operation: SelectModify,
        from: Option<usize>,
        fixated_by_me: usize,
        scheduler_reductions: u64,
        prior_matches: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let tb = self.db_table();
        let fixed = &self.common().fix_count;
        let counters = &self.common().counters;
        let storage = self.hash_mut();
        TableReadGuard::db_select_hash_modify(
            HashTableWrite::Exclusive(storage, counters),
            (tb, fixed, scheduler_reductions),
            matcher,
            operation,
            from,
            fixated_by_me,
            prior_matches,
        )
    }
}

impl crate::db::TableReadGuard<'_> {
    /// Run the write callbacks under hash stripe locks with the table read-locked.
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash,
    // match_traverse, next_slot_w), OTP-29.1.1.
    fn hash_modify_cycle_shared(
        &self,
        matcher: (&mut crate::CP<'_>, &MatchProgram),
        operation: SelectModify,
        from: Option<usize>,
        fixated_by_me: usize,
        scheduler_reductions: u64,
        prior_matches: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        Self::db_select_hash_modify(
            HashTableWrite::FineLocked(
                self.hash(),
                &self.common().counters,
                self.hash_resize_state(),
            ),
            (
                self.db_table(),
                &self.common().fix_count,
                scheduler_reductions,
            ),
            matcher,
            operation,
            from,
            fixated_by_me,
            prior_matches,
        )
    }
}

impl TableReadGuard<'_> {
    // Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash),
    // OTP-29.1.1.
    fn db_select_hash_modify(
        mut storage: HashTableWrite<'_>,
        (tb, fixed, scheduler_reductions): (&DbTable, &std::sync::atomic::AtomicUsize, u64),
        (c_p, program): (&mut crate::CP<'_>, &MatchProgram),
        operation: SelectModify,
        from: Option<usize>,
        fixated_by_me: usize,
        prior_matches: usize,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        if from.is_none() && operation == SelectModify::Replace && !program.keeps_key(tb.keypos()) {
            return Err(EtsError::BadArg);
        }
        let keypos = tb.keypos();
        let compressed = tb.is_compressed();
        let fixed_count = || fixed.load(AtomicOrdering::Acquire);
        let slots = if from.is_none() {
            analyze_pattern(storage.as_ref(), keypos, program)
        } else {
            None
        };
        let mut runner = program.runner(Some(c_p.process()));
        let self_ = crate::native_hooks::from_raw(
            c_p.heap()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let true_atom = Term::atom(global_true());
        let (end, changed) = storage.match_traverse_write(
            from.unwrap_or(0),
            slots.as_deref(),
            HASH_SELECT_ITERATIONS,
            fixed_count,
            fixated_by_me,
            |object| {
                object.with_term_for_filter(keypos, crate::db::HASH_DBTERM_OFFSET, |term, _| {
                    runner.run_temporary((Some(&mut *c_p), self_), (term, &[]), |result| {
                        Ok(match (operation, result) {
                            (SelectModify::Delete, Some(result)) if result == true_atom => {
                                crate::db::hash::HashModifyAction::Delete
                            }
                            (SelectModify::Replace, Some(result)) => {
                                let replacement = StoredTerm::copy_for_table(
                                    Some(&tb.common().counters),
                                    result,
                                    compressed,
                                    keypos,
                                );
                                crate::db::hash::HashModifyAction::Replace(replacement)
                            }
                            _ => crate::db::hash::HashModifyAction::Keep,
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
        let storage = self.hash();
        let slots = if from.is_none() {
            analyze_pattern(storage, self.keypos(), program)
        } else {
            None
        };
        storage.match_traverse_read(from.unwrap_or(0), slots.as_deref(), iterations, full, visit)
    }

    /// `match_traverse` with `select_chunk_on_match_res` for a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c:1835-1960 (match_traverse) and :2176-2200
    // (select_chunk_on_match_res), OTP-29.1.1.
    fn select_chunk_cycle(
        &self,
        c_p: &mut crate::CP<'_>,
        program: &MatchProgram,
        from: Option<usize>,
        chunk: Chunk,
        match_list: Term,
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
        let mut runner = program.runner(Some(c_p.process()));
        let compressed = self.db_table().is_compressed();
        let keypos = self.keypos();
        let held = std::cell::Cell::new(got);
        let matches = std::cell::Cell::new(match_list);
        let end = self.hash_scan(
            program,
            from,
            HASH_SELECT_ITERATIONS,
            || chunk > 0 && held.get() >= chunk,
            |object| {
                if compressed {
                    return object.with_term_for_filter(
                        keypos,
                        crate::db::HASH_DBTERM_OFFSET,
                        |term, stored| {
                            let result = runner.run_with_context_sized(c_p, term, stored, &[])?;
                            select_chunk_on_match_res(result, c_p, &matches, &held);
                            Ok(())
                        },
                    );
                }
                let result = runner.run_with_context_sized(
                    c_p,
                    uncompressed_dbterm_tuple(object),
                    Some(&object.data),
                    &[],
                )?;
                select_chunk_on_match_res(result, c_p, &matches, &held);
                Ok(())
            },
        )?;
        Ok((end, matches.get(), held.get()))
    }

    /// One `select_count` cycle: the objects the program selected and where the cycle ended.
    // Port of erts/emulator/beam/erl_db_hash.c, select_count_on_match_res,
    // OTP-29.1.1.
    fn select_count_cycle(
        &self,
        c_p: &mut crate::CP<'_>,
        program: &MatchProgram,
        from: Option<usize>,
    ) -> Result<(HashScanEnd, usize), EtsError> {
        let true_atom = Term::atom(global_true());
        let mut runner = program.runner(Some(c_p.process()));
        let self_ = crate::native_hooks::from_raw(
            c_p.heap()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let mut count = 0;
        let end = self.hash_scan(
            program,
            from,
            HASH_SELECT_ITERATIONS,
            || false,
            |object| {
                let on_match = |result| {
                    count += usize::from(result == Some(true_atom));
                    Ok(())
                };
                if self.db_table().is_compressed() {
                    object.with_term_for_filter(
                        self.keypos(),
                        crate::db::HASH_DBTERM_OFFSET,
                        |term, _| {
                            runner.run_temporary((Some(&mut *c_p), self_), (term, &[]), on_match)
                        },
                    )
                } else {
                    runner.run_temporary(
                        (Some(&mut *c_p), self_),
                        (uncompressed_dbterm_tuple(object), &[]),
                        on_match,
                    )
                }
            },
        )?;
        Ok((end, count))
    }
}

// The select entries of `db_hash` in `tb->common.meth`, with their continuations.

/// The continuation state of `select_chunk_context_t` and of a simple trap.
// Port of erts/emulator/beam/erl_db_hash.c (select_chunk_context_t, traverse_context_t),
// OTP-29.1.1.
struct HashSelectContext {
    /// The slot to resume from; `usize::MAX` for `-1`, `None` for a new traversal.
    slot: Option<usize>,
    matches: Term,
    got: usize,
    /// `prev_continuation_tptr[4]`, the match program reference of a resumed call.
    reference: Option<Term>,
    program: MatchProgram,
    chunk: usize,
}

impl HashSelectContext {
    fn new(program: MatchProgram, chunk: usize) -> Self {
        Self {
            slot: None,
            matches: Term::NIL,
            got: 0,
            reference: None,
            program,
            chunk,
        }
    }
}

/// `db_match_compile` of a select call; `None` when nothing can match (`[]`).
// Port of erts/emulator/beam/erl_db_hash.c (match_traverse, analyze_pattern) and
// erl_db_tree.c (analyze_pattern), OTP-29.1.1.
pub(in crate::db) fn select_compile(pattern: Term) -> Result<Option<MatchProgram>, EtsError> {
    if pattern == Term::NIL {
        Ok(None)
    } else {
        MatchProgram::compile(pattern).map(Some)
    }
}

/// The tuple of a continuation the BIF checked.
pub(in crate::db) fn continuation_tuple<'h>(
    term: Term,
) -> Result<arinsal_term::raw::Tuple<'h>, EtsError> {
    arinsal_term::raw::Tuple::try_from(term)
        .ok()
        .filter(|tuple| tuple.arity() != 0)
        .ok_or(EtsError::BadArg)
}

/// A match list of a continuation: `[]` or a list cell.
pub(in crate::db) fn continuation_list(list: Term) -> Option<Term> {
    (list == Term::NIL || list.classify() == arinsal_term::TermKind::List).then_some(list)
}

/// A count of a continuation, small or big.
pub(in crate::db) fn continuation_count(got: Term) -> Option<usize> {
    got.as_small()
        .map(i128::from)
        .or_else(|| arinsal_term::raw::bignum_to_i128(got))
        .and_then(|value| usize::try_from(value).ok())
}

/// `make_small(ctx->safety)` of a trap continuation.
fn decode_safety(term: Term) -> Option<IterSafety> {
    match term.as_small() {
        Some(0) => Some(IterSafety::Unsafe),
        Some(1) => Some(IterSafety::SafeLocked),
        Some(2) => Some(IterSafety::Safe),
        _ => None,
    }
}

fn encode_safety(safety: IterSafety) -> i64 {
    match safety {
        IterSafety::Unsafe => 0,
        IterSafety::SafeLocked => 1,
        IterSafety::Safe => 2,
    }
}

fn slot_term(slot: usize) -> Option<Term> {
    Term::small(if slot == usize::MAX { -1 } else { slot as i64 })
}

/// Decode a select continuation: the 6-tuple user continuation, or the 7-tuple trap
/// continuation whose safety replaces `*safety_p`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_continue_hash), OTP-29.1.1.
fn decode_select_continuation(
    tuple: arinsal_term::raw::Tuple<'_>,
    safety_p: &mut IterSafety,
) -> Option<HashSelectContext> {
    match tuple.arity() {
        6 => {}
        7 => *safety_p = decode_safety(tuple.get(6)?)?,
        _ => return None,
    }
    let slot = tuple.get(1)?.as_small()?;
    let chunk = tuple.get(2)?.as_small()?;
    let got = tuple.get(5)?.as_small()?;
    if chunk < 0 || got < 0 {
        return None;
    }
    let reference = tuple.get(3)?;
    let program = MatchProgram::from_reference(reference)?;
    Some(HashSelectContext {
        got: got as usize,
        reference: Some(reference),
        program,
        chunk: chunk as usize,
        slot: Some(if slot < 0 { usize::MAX } else { slot as usize }),
        matches: continuation_list(tuple.get(4)?)?,
    })
}

/// Decode a simple trap continuation `{Tid, Slot, MatchProgram, Got, Safety}`.
// Port of erts/emulator/beam/erl_db_hash.c (unpack_simple_continuation), OTP-29.1.1.
fn unpack_simple_continuation(
    tuple: arinsal_term::raw::Tuple<'_>,
    safety_p: &mut IterSafety,
) -> Option<HashSelectContext> {
    if tuple.arity() != 5 {
        return None;
    }
    let got = continuation_count(tuple.get(3)?)?;
    let slot = tuple.get(1)?.as_small()?;
    let reference = tuple.get(2)?;
    *safety_p = decode_safety(tuple.get(4)?)?;
    Some(HashSelectContext {
        got,
        reference: Some(reference),
        program: MatchProgram::from_reference(reference)?,
        chunk: 0,
        slot: Some(if slot < 0 { usize::MAX } else { slot as usize }),
        matches: Term::NIL,
    })
}

/// The result of a traversal whose buckets are exhausted or whose chunk filled: the list,
/// or the pair with the continuation of the next page.
// Port of erts/emulator/beam/erl_db_hash.c (select_chunk_on_loop_ended,
// select_chunk_continue_on_loop_ended), OTP-29.1.1.
fn select_chunk_on_loop_ended<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    ctx: &HashSelectContext,
    (mut matches, got): (Term, usize),
    slot: Option<usize>,
) -> Option<Term> {
    use arinsal_term::raw::Cons;
    let chunk = ctx.chunk;
    let rest_size = got.saturating_sub(chunk);
    let mut rest = Term::NIL;
    if rest_size != 0 {
        if ctx.reference.is_some() {
            // The list may have been in user space: copy the rest.
            for _ in 0..rest_size {
                let cell = Cons::try_from(matches).ok()?;
                rest = TermBuilder::new(heap).cons(cell.head(), rest);
                matches = cell.tail();
            }
        } else {
            rest = matches;
            let mut last = matches;
            for _ in 1..rest_size {
                last = Cons::try_from(last).ok()?.tail();
            }
            let last = Cons::try_from(last).ok()?;
            matches = last.tail();
            last.set_tail(Term::NIL);
        }
    }
    if rest != Term::NIL || slot.is_some() {
        let reference = ctx.reference.unwrap_or_else(|| ctx.program.reference(heap));
        let slot = slot.map_or(-1, |slot| slot as i64);
        let continuation = TermBuilder::new(heap)
            .tuple(&[
                tid,
                Term::small(slot)?,
                Term::small(chunk as i64)?,
                reference,
                rest,
                Term::small(rest_size as i64)?,
            ])
            .ok()?;
        return TermBuilder::new(heap).tuple(&[matches, continuation]).ok();
    }
    if matches != Term::NIL {
        return TermBuilder::new(heap)
            .tuple(&[matches, Term::atom(atoms::EOT)])
            .ok();
    }
    Some(Term::atom(atoms::EOT))
}

/// `tid` of a first trap or page: a name is replaced by the table id.
// Port of erts/emulator/beam/erl_db_hash.c (select_chunk_on_trap, on_simple_trap), OTP-29.1.1.
fn continuation_tid<H: HeapAlloc>(
    tb: &TableReadGuard<'_>,
    tid: Term,
    reference: Option<Term>,
    heap: &mut H,
) -> Term {
    if reference.is_none() && tid.as_atom().is_some() {
        tb.common().tid_term(heap)
    } else {
        tid
    }
}

/// One `match_traverse` cycle of a select or select_count and its callbacks.
// Port of erts/emulator/beam/erl_db_hash.c (match_traverse, match_traverse_continue,
// select_chunk_on_loop_ended, select_chunk_on_trap, select_count_on_loop_ended,
// select_count_on_trap, on_simple_trap), OTP-29.1.1.
fn select_traverse(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    ctx: &HashSelectContext,
    safety: IterSafety,
    count: bool,
) -> Result<Term, EtsError> {
    use crate::natives::bif::bump_reds;
    let program = &ctx.program;
    let (end, matches, got) = if count {
        tb.select_count_cycle(p, program, ctx.slot)
            .map(|(end, counted)| (end, Term::NIL, ctx.got + counted))
    } else {
        tb.select_chunk_cycle(
            p,
            program,
            ctx.slot,
            Chunk {
                size: ctx.chunk,
                held: ctx.got,
            },
            ctx.matches,
        )
    }?;
    let visited = HASH_SELECT_ITERATIONS - end.iterations_left;
    if let Some(slot) = end.trap_slot {
        crate::natives::bif::bump_all_reds(p);
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        let tid = continuation_tid(tb, tid, ctx.reference, &mut heap);
        let reference = ctx
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let slot = slot_term(slot).ok_or(EtsError::BadArg)?;
        let safety = Term::small(encode_safety(safety)).ok_or(EtsError::BadArg)?;
        let (continuation, export) = if count {
            let got = TermBuilder::new(&mut heap).int_from_i128(got as i128);
            (
                TermBuilder::new(&mut heap).tuple(&[tid, slot, reference, got, safety]),
                crate::natives::erl_db::ets_count_trap_export(),
            )
        } else {
            let chunk = Term::small(ctx.chunk as i64).ok_or(EtsError::BadArg)?;
            let got = Term::small(got as i64).ok_or(EtsError::BadArg)?;
            (
                TermBuilder::new(&mut heap)
                    .tuple(&[tid, slot, chunk, reference, matches, got, safety]),
                crate::natives::erl_db::ets_select_trap_export(),
            )
        };
        let continuation = continuation.map_err(|_| EtsError::BadArg)?;
        return Ok(crate::natives::bif::erts_bif_prep_trap_ret(
            p,
            export,
            &[continuation],
        ));
    }
    if ctx.chunk != 0 && ctx.reference.is_none() && visited == 0 {
        return Ok(Term::atom(atoms::EOT));
    }
    bump_reds(p, visited.clamp(0, i32::MAX as isize) as i32);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    if count {
        return Ok(TermBuilder::new(&mut heap).int_from_i128(got as i128));
    }
    if ctx.chunk == 0 {
        return Ok(matches);
    }
    let tid = continuation_tid(tb, tid, ctx.reference, &mut heap);
    select_chunk_on_loop_ended(&mut heap, tid, ctx, (matches, got), end.chunk_slot)
        .ok_or(EtsError::BadArg)
}

/// `db_select_chunk` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_chunk_hash), OTP-29.1.1.
pub(super) fn db_select_chunk_hash(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    pattern: Term,
    chunk_size: usize,
    _reverse: bool,
    safety: IterSafety,
) -> Result<Term, EtsError> {
    let Some(program) = select_compile(pattern)? else {
        // select_chunk_on_nothing_can_match
        return Ok(if chunk_size > 0 {
            Term::atom(atoms::EOT)
        } else {
            Term::NIL
        });
    };
    let ctx = HashSelectContext::new(program, chunk_size);
    select_traverse(p, tb, tid, &ctx, safety, false)
}

/// `db_select` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_hash), OTP-29.1.1.
pub(super) fn db_select_hash(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    pattern: Term,
    reverse: bool,
    safety: IterSafety,
) -> Result<Term, EtsError> {
    db_select_chunk_hash(p, tb, tid, pattern, 0, reverse, safety)
}

/// `db_select_continue` of `db_hash`: a trapped select or the continuation of a page.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_continue_hash), OTP-29.1.1.
pub(super) fn db_select_continue_hash(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    continuation: Term,
    safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    let tuple = continuation_tuple(continuation)?;
    let ctx = decode_select_continuation(tuple, safety_p).ok_or(EtsError::BadArg)?;
    let tid = tuple.get(0).ok_or(EtsError::BadArg)?;
    select_traverse(p, tb, tid, &ctx, *safety_p, false)
}

/// `db_select_count` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_count_hash), OTP-29.1.1.
pub(super) fn db_select_count_hash(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    pattern: Term,
    safety: IterSafety,
) -> Result<Term, EtsError> {
    let Some(program) = select_compile(pattern)? else {
        // select_count_on_nothing_can_match
        return Term::small(0).ok_or(EtsError::BadArg);
    };
    let ctx = HashSelectContext::new(program, 0);
    select_traverse(p, tb, tid, &ctx, safety, true)
}

/// `db_select_count_continue` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_count_continue_hash), OTP-29.1.1.
pub(super) fn db_select_count_continue_hash(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    continuation: Term,
    safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    let tuple = continuation_tuple(continuation)?;
    let ctx = unpack_simple_continuation(tuple, safety_p).ok_or(EtsError::BadArg)?;
    let tid = tuple.get(0).ok_or(EtsError::BadArg)?;
    select_traverse(p, tb, tid, &ctx, *safety_p, true)
}

/// One write `match_traverse` cycle of select_delete or select_replace and its callbacks.
// Port of erts/emulator/beam/erl_db_hash.c (match_traverse, match_traverse_continue,
// select_delete_on_loop_ended, select_delete_on_trap, select_replace_on_loop_ended,
// select_replace_on_trap, on_simple_trap), OTP-29.1.1.
fn select_modify_traverse(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    ctx: &HashSelectContext,
    (safety, fixated_by_me): (IterSafety, usize),
    operation: SelectModify,
) -> Result<Term, EtsError> {
    use crate::natives::bif::bump_reds;
    let program = &ctx.program;
    let (end, changed) = crate::erts_proc_sched_data(p, |p, esdp| {
        let scheduler_reductions =
            if operation == SelectModify::Delete && tb.counters().is_decentralized() {
                esdp.reductions()
            } else {
                0
            };
        match &mut *tb {
            TableGuard::Read(tb) => tb.hash_modify_cycle_shared(
                (p, program),
                operation,
                ctx.slot,
                fixated_by_me,
                scheduler_reductions,
                ctx.got,
            ),
            TableGuard::Write(tb) => tb.hash_modify_cycle(
                (p, program),
                operation,
                ctx.slot,
                fixated_by_me,
                scheduler_reductions,
                ctx.got,
            ),
        }
    })
    .expect("ETS select runs on a normal scheduler")?;
    let total = ctx.got + changed;
    let used = HASH_SELECT_ITERATIONS - end.iterations_left;
    let charge = if operation == SelectModify::Replace {
        (used + total.min(2000) as isize).min(2000)
    } else {
        used
    };
    if let Some(slot) = end.trap_slot {
        crate::natives::bif::bump_all_reds(p);
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        let tid = continuation_tid(tb, tid, ctx.reference, &mut heap);
        let reference = ctx
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let slot = slot_term(slot).ok_or(EtsError::BadArg)?;
        let got = TermBuilder::new(&mut heap).int_from_i128(total as i128);
        let safety = Term::small(encode_safety(safety)).ok_or(EtsError::BadArg)?;
        let continuation = TermBuilder::new(&mut heap)
            .tuple(&[tid, slot, reference, got, safety])
            .map_err(|_| EtsError::BadArg)?;
        let export = match operation {
            SelectModify::Delete => crate::natives::erl_db::ets_select_delete_trap_export(),
            SelectModify::Replace => crate::natives::erl_db::ets_replace_trap_export(),
        };
        return Ok(crate::natives::bif::erts_bif_prep_trap_ret(
            p,
            export,
            &[continuation],
        ));
    }
    bump_reds(p, charge.clamp(0, i32::MAX as isize) as i32);
    Ok(
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
            .int_from_i128(total as i128),
    )
}

/// `db_select_delete` and `db_select_replace` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash, db_select_replace_hash),
// OTP-29.1.1.
fn db_select_modify_hash(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    pattern: Term,
    safety: IterSafety,
    operation: SelectModify,
) -> Result<Term, EtsError> {
    let Some(program) = select_compile(pattern)? else {
        // select_delete_on_nothing_can_match, select_replace_on_nothing_can_match
        return Term::small(0).ok_or(EtsError::BadArg);
    };
    let fixated_by_me = usize::from(tb.write_concurrency() != WriteConcurrency::Disabled);
    let ctx = HashSelectContext::new(program, 0);
    select_modify_traverse(p, tb, tid, &ctx, (safety, fixated_by_me), operation)
}

/// `db_select_delete_continue` and `db_select_replace_continue` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_continue_hash,
// db_select_replace_continue_hash), OTP-29.1.1.
fn db_select_modify_continue_hash(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    continuation: Term,
    safety_p: &mut IterSafety,
    operation: SelectModify,
) -> Result<Term, EtsError> {
    let tuple = continuation_tuple(continuation)?;
    let ctx = unpack_simple_continuation(tuple, safety_p).ok_or(EtsError::BadArg)?;
    let tid = tuple.get(0).ok_or(EtsError::BadArg)?;
    // ONLY_WRITER(p, tb) ? 0 : 1
    let caller = crate::natives::ets::c_p_id(p.process());
    let fixated_by_me =
        usize::from(tb.protection() == Protection::Public || !exact_eq(tb.owner(), caller));
    select_modify_traverse(p, tb, tid, &ctx, (*safety_p, fixated_by_me), operation)
}

/// `db_select_delete` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_hash), OTP-29.1.1.
pub(super) fn db_select_delete_hash(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    pattern: Term,
    safety: IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_hash(p, tb, tid, pattern, safety, SelectModify::Delete)
}

/// `db_select_delete_continue` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_delete_continue_hash), OTP-29.1.1.
pub(super) fn db_select_delete_continue_hash(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    continuation: Term,
    safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_continue_hash(p, tb, continuation, safety_p, SelectModify::Delete)
}

/// `db_select_replace` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_replace_hash), OTP-29.1.1.
pub(super) fn db_select_replace_hash(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    pattern: Term,
    safety: IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_hash(p, tb, tid, pattern, safety, SelectModify::Replace)
}

/// `db_select_replace_continue` of `db_hash`.
// Port of erts/emulator/beam/erl_db_hash.c (db_select_replace_continue_hash), OTP-29.1.1.
pub(super) fn db_select_replace_continue_hash(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    continuation: Term,
    safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_continue_hash(p, tb, continuation, safety_p, SelectModify::Replace)
}
