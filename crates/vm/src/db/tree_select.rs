//! Budgeted traversal of ordered tables for `select`, `match`, `match_object` and
//! `select_count`.
//!
//! The VM drives one cycle per call of `db_select_tree` and keeps what a trapped call
//! resumes from: the key of the last object visited, the count and the results so far.

use super::*;
use match_spec::{
    MatchProgram, cmp_partly_bound, cons, db_match_keeps_key, has_map, is_fully_bound,
    is_match_variable, match_spec_clause, match_spec_clause_count, match_spec_term_array,
    partly_bound_can_match_greater, partly_bound_can_match_lesser,
};

/// Objects one traversal cycle visits before the call traps.
// Port of the `sc.max = 1000` in db_select_tree_common, db_select_continue_tree_common and
// db_select_count_tree_common in erts/emulator/beam/erl_db_tree.c, OTP-29.1.1.
pub const TREE_SELECT_ITERATIONS: isize = 1000;

/// A key kept outside the table, where writers cannot free it.
pub struct SavedKey {
    heap: VecHeap,
    term: Term,
}

impl SavedKey {
    /// Copy `key` out of its heap.
    pub fn new(key: Term) -> Result<Self, EtsError> {
        let size = arinsal_term::size_object(key);
        let mut heap = VecHeap::with_initial_chunk_words(size);
        let term = arinsal_term::copy_struct(key, &mut heap, size);
        Ok(Self { heap, term })
    }

    /// The key.
    pub fn term(&self) -> Term {
        let _keep_live = &self.heap;
        self.term
    }

    // Port of erts/emulator/beam/erl_db_catree.c (save_iter_search_key), OTP-29.1.1.
    pub(in crate::db) fn save_search_key(
        slot: &mut Option<Self>,
        key: Term,
    ) -> Result<(), EtsError> {
        if let Some(saved) = slot {
            if key.is_pointer() && key != saved.term {
                let size = arinsal_term::size_object(key);
                saved.heap.reset(size);
                saved.term = arinsal_term::copy_struct(key, &mut saved.heap, size);
            } else {
                saved.term = key;
            }
        } else {
            *slot = Some(Self::new(key)?);
        }
        Ok(())
    }
}

/// Where a trapped traversal resumes.
pub enum ScanPosition {
    /// The next bucket of a hash table.
    Slot(usize),
    /// The key of the last object an ordered table traversal visited.
    After(SavedKey),
}

// Port of erts/emulator/beam/erl_db_tree.c:229 (ms_key_boundness, mp_info), OTP-29.1.1.
#[derive(Clone, Copy)]
enum TreeKeys {
    Impossible,
    Unbound,
    Partial { least: Term, most: Term },
    Bound(Term),
}

// Port of erts/emulator/beam/erl_db_tree.c:2756 (analyze_pattern), OTP-29.1.1.
fn analyze_pattern(
    keypos: usize,
    mut pattern: Term,
    validate_key: bool,
) -> Result<(MatchProgram, TreeKeys), EtsError> {
    const UNBOUND: u8 = 0;
    const PARTIAL: u8 = 1;
    const BOUND: u8 = 2;
    const IMPOSSIBLE: u8 = 3;
    let count = match_spec_clause_count(pattern)?;
    let mut stack = [Term::NIL; 30];
    let mut allocated;
    let words = if count > 10 {
        allocated = arinsal_alloc::typed::AllocBlock::new(
            arinsal_alloc::typed::ErtsAlcType::DB_TMP,
            count * 3,
        );
        match_spec_term_array(&mut allocated, count * 3)
    } else {
        &mut stack[..count * 3]
    };
    let (matches, words) = words.split_at_mut(count);
    let (guards, bodies) = words.split_at_mut(count);
    let mut boundness = IMPOSSIBLE;
    let mut least = None;
    let mut most = None;
    for i in 0..count {
        let (clause, tail) = cons(pattern).unwrap();
        let [head, guard, body] = match_spec_clause(clause)?;
        matches[i] = head;
        guards[i] = guard;
        bodies[i] = body;
        pattern = tail;
        if validate_key && !db_match_keeps_key(keypos, head, body) {
            return Err(EtsError::BadArg);
        }
        let (kind, key) = if is_match_variable(head) {
            (UNBOUND, None)
        } else {
            match key_of(head, keypos) {
                Err(_) => (IMPOSSIBLE, None),
                Ok(key) if is_fully_bound(key) => (BOUND, Some(key)),
                Ok(key) if !is_match_variable(key) && !has_map(key) => (PARTIAL, Some(key)),
                Ok(_) => (UNBOUND, None),
            }
        };
        if let Some(key) = key {
            if least.is_none_or(|term| partly_bound_can_match_lesser(key, term)) {
                least = Some(key);
            }
            if most.is_none_or(|term| partly_bound_can_match_greater(key, term)) {
                most = Some(key);
            }
        }
        boundness = boundness.min(kind);
    }
    let keys = match (boundness, least, most) {
        (IMPOSSIBLE, ..) => TreeKeys::Impossible,
        (BOUND, Some(least), Some(most)) if cmp(least, most) == 0 => TreeKeys::Bound(least),
        (BOUND | PARTIAL, Some(least), Some(most)) => TreeKeys::Partial { least, most },
        _ => TreeKeys::Unbound,
    };
    let program = MatchProgram::db_match_compile(matches, guards, bodies)?;
    Ok((program, keys))
}

impl TreeKeys {
    /// Where a traversal in the given direction stops. A traversal that starts at the high
    /// end stops below `least`, one that starts at the low end stops above `most`.
    fn end_condition(&self, backwards: bool) -> Term {
        match *self {
            TreeKeys::Partial { least, most } => {
                if backwards {
                    least
                } else {
                    most
                }
            }
            _ => Term::NIL,
        }
    }
}

/// Test a continuation's end condition against the last key visited.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_continue_tree_common), OTP-29.1.1.
pub fn past_end_condition(end: Term, backwards: bool, key: Term) -> bool {
    if end == Term::NIL {
        return false;
    }
    let order = cmp_partly_bound(end, key);
    (backwards && order > 0) || (!backwards && order < 0)
}

/// Where one traversal cycle ended.
pub struct TreeScanEnd {
    /// Objects left of the budget; zero when the cycle stopped on it.
    pub iterations_left: isize,
    /// The key the next cycle resumes after, when the cycle stopped before the table or the
    /// range ended.
    pub resume_key: Option<SavedKey>,
    /// The match pattern's end condition on the initial traversal.
    pub end_condition: Term,
    /// A single bound key used the one-record path.
    pub key_bound: bool,
}

/// One write cycle of the ordered `match_traverse` walk.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_tree_common,
// db_select_replace_tree_common), OTP-29.1.1.
pub struct TreeModifyEnd {
    /// Objects left in the 1000-object cycle.
    pub iterations_left: isize,
    /// Key of the last object visited when another cycle is needed.
    pub resume_key: Option<SavedKey>,
    /// Objects whose match result changed the table.
    pub changed: usize,
    /// The one-record bound-key path returns without charging reductions.
    pub key_bound: bool,
    pub(in crate::db) last_erased: Option<TreeDbTerm>,
}

impl TreeModifyEnd {
    pub(in crate::db) fn new(key_bound: bool) -> Self {
        Self {
            iterations_left: TREE_SELECT_ITERATIONS,
            resume_key: None,
            changed: 0,
            key_bound,
            last_erased: None,
        }
    }

    // Port of erts/emulator/beam/erl_db_tree.c (doit_select_delete), OTP-29.1.1.
    pub(in crate::db) fn free_last_erased(&mut self, counters: &flxctr::FlxCtr) {
        if let Some(row) = self.last_erased.take() {
            dbterm::db_free_term(counters, row);
        }
    }
}

impl TableWriteGuard<'_> {
    /// Run one bounded ordered-table `select_delete` or `select_replace` cycle.
    // Port of erts/emulator/beam/erl_db_tree.c (traverse_backwards,
    // traverse_update_backwards, doit_select_delete, doit_select_replace), OTP-29.1.1.
    fn tree_modify_cycle(
        &mut self,
        c_p: &mut crate::CP<'_>,
        matcher: &MatchProgram,
        operation: SelectModify,
        scan: (TreeKeys, Option<(Term, Term)>),
    ) -> Result<(TreeModifyEnd, Term), EtsError> {
        let tb = self.db_table();
        let counters = &self.common().counters;
        let roots = if tb.is_tree_table() {
            (Some(self.tree_mut()), None)
        } else {
            (None, Some(&*self.catree_mut()))
        };
        TableReadGuard::db_select_modify_tree_common(
            c_p, roots, counters, tb, matcher, operation, scan,
        )
    }
}

impl TableReadGuard<'_> {
    /// Run one ordered mutation cycle using CA-tree base write locks under LCK_WRITE_REC.
    // Port of erts/emulator/beam/erl_db_catree.c (db_select_delete_catree,
    // db_select_replace_catree), OTP-29.1.1.
    fn tree_modify_cycle_shared(
        &self,
        c_p: &mut crate::CP<'_>,
        matcher: &MatchProgram,
        operation: SelectModify,
        scan: (TreeKeys, Option<(Term, Term)>),
    ) -> Result<(TreeModifyEnd, Term), EtsError> {
        Self::db_select_modify_tree_common(
            c_p,
            (None, Some(self.catree())),
            &self.common().counters,
            self.db_table(),
            matcher,
            operation,
            scan,
        )
    }

    // Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_tree_common,
    // db_select_replace_tree_common), OTP-29.1.1.
    fn db_select_modify_tree_common(
        c_p: &mut crate::CP<'_>,
        (root, catree): (Option<&mut TreeRoot>, Option<&CATree>),
        counters: &flxctr::FlxCtr,
        tb: &DbTable,
        program: &MatchProgram,
        operation: SelectModify,
        (keys, continuation): (TreeKeys, Option<(Term, Term)>),
    ) -> Result<(TreeModifyEnd, Term), EtsError> {
        let keypos = tb.keypos();
        let compressed = tb.is_compressed();
        let (after, end_condition) = match continuation {
            Some((key, end)) => (Some(key), end),
            None => (None, keys.end_condition(true)),
        };
        if matches!(keys, TreeKeys::Impossible) {
            return Ok((TreeModifyEnd::new(false), end_condition));
        }
        let bound_key = match keys {
            TreeKeys::Bound(key) => Some(key),
            _ => None,
        };
        let self_ = c_p.proc_ptr();
        let true_atom = Term::atom(global_true());
        let mut evaluate = |object: &StoredTerm| {
            object.with_term_for_filter(keypos, crate::db::TREE_DBTERM_OFFSET, |term| {
                program.run_temporary((Some(&mut *c_p), self_), (term, &[]), |result| {
                    Ok(match (operation, result) {
                        (SelectModify::Delete, Some(result)) if result == true_atom => {
                            catree::SelectModifyAction::Delete
                        }
                        (SelectModify::Replace, Some(result)) => {
                            catree::SelectModifyAction::Replace(StoredTerm::copy_for_table(
                                Some(counters),
                                result,
                                compressed,
                                keypos,
                            ))
                        }
                        _ => catree::SelectModifyAction::Keep,
                    })
                })
            })
        };
        let upper = match keys {
            TreeKeys::Partial { most, .. } => Some(most),
            _ => None,
        };
        let visit = |object: &StoredTerm| {
            if after.is_none() && past_end_condition(end_condition, true, object.key(keypos)) {
                return Ok(None);
            }
            evaluate(object).map(Some)
        };
        let mut end = if let Some(tree) = catree {
            tree.traverse_modify(tb.common(), operation, (bound_key, after, upper), visit)?
        } else {
            root.expect("plain ordered table root").traverse_modify(
                counters,
                keypos,
                operation,
                (bound_key, after, upper),
                visit,
            )?
        };
        if after.is_some()
            && end
                .resume_key
                .as_ref()
                .is_some_and(|key| past_end_condition(end_condition, true, key.term()))
        {
            end.resume_key = None;
        }
        Ok((end, end_condition))
    }

    /// One traversal cycle. `visit` returns true to stop after the object it was given (a
    /// chunk is full); the cycle also stops when `max` objects were visited, and, in the first
    /// cycle of a call, before an object outside the key range, which costs nothing. A resumed
    /// cycle (`after` is given) runs on through objects outside the range.
    // Port of erts/emulator/beam/erl_db_tree.c, traverse_backwards, traverse_forward,
    // doit_select, doit_select_count and doit_select_chunk, OTP-29.1.1.
    fn tree_scan(
        &self,
        keys: TreeKeys,
        backwards: bool,
        after: Option<Term>,
        budget: isize,
        mut visit: impl FnMut(&StoredTerm) -> Result<bool, EtsError>,
    ) -> Result<TreeScanEnd, EtsError> {
        let keypos = self.keypos();
        let end_condition = keys.end_condition(backwards);
        let mut end = TreeScanEnd {
            iterations_left: budget,
            resume_key: None,
            end_condition,
            key_bound: matches!(keys, TreeKeys::Bound(_)),
        };
        match keys {
            TreeKeys::Impossible => return Ok(end),
            TreeKeys::Bound(key) => {
                // A bound key visits at most the object stored under it.
                if self.db_table().is_tree_table() {
                    if let Some(object) = self.tree().get(&self.common().counters, key, keypos) {
                        visit(object)?;
                    }
                } else {
                    self.catree().with_matching(self.common(), key, |object| {
                        object.map_or(Ok(false), &mut visit)
                    })?;
                }
                return Ok(end);
            }
            _ => {}
        }
        let start = match keys {
            TreeKeys::Partial { least, most } => Some(if backwards { most } else { least }),
            _ => None,
        };
        let mut step = |object: &StoredTerm| -> Result<bool, EtsError> {
            let key = object.key(keypos);
            if past_end_condition(end_condition, backwards, key) {
                return Ok(true);
            }
            let full = visit(object)?;
            end.iterations_left -= 1;
            let stop = full || end.iterations_left == 0;
            if stop {
                end.resume_key = Some(SavedKey::new(key)?);
            }
            Ok(stop)
        };
        if self.db_table().is_tree_table() {
            {
                Node::scan_with_stack(
                    self.tree(),
                    &self.common().counters,
                    backwards,
                    (after, start),
                    keypos,
                    &mut step,
                )?;
            }
        } else {
            {
                self.catree()
                    .scan(self.common(), backwards, (after, start), &mut step)?;
            }
        }
        Ok(end)
    }

    /// Run the ordered match traversal, consing each result onto its accumulator.
    // Port of erts/emulator/beam/erl_db_tree.c (doit_select, doit_select_chunk), OTP-29.1.1.
    fn select_tree_cycle(
        &self,
        c_p: &mut crate::CP<'_>,
        program: &MatchProgram,
        backwards: bool,
        (keys, after): (TreeKeys, Option<Term>),
        (chunk_size, mut got, mut accum): (usize, usize, Term),
    ) -> Result<(TreeScanEnd, Term, usize), EtsError> {
        let end = self.tree_scan(keys, backwards, after, TREE_SELECT_ITERATIONS, |object| {
            object.with_term_for_filter(self.keypos(), crate::db::TREE_DBTERM_OFFSET, |term| {
                let result = program.db_match_dbterm_uncompressed(
                    c_p.proc_ptr(),
                    term,
                    match_spec::ERTS_PAM_COPY_RESULT,
                );
                if !result.is_non_value() {
                    accum = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(c_p.heap_mut()))
                        .cons(result, accum);
                    if chunk_size != 0 {
                        got += 1;
                    }
                }
                Ok(chunk_size != 0 && got == chunk_size)
            })
        })?;
        Ok((end, accum, got))
    }

    /// One `select_count` cycle: the objects the program selected and where the cycle ended.
    // Port of erts/emulator/beam/erl_db_tree.c, doit_select_count, OTP-29.1.1.
    fn select_count_tree_cycle(
        &self,
        c_p: &mut crate::CP<'_>,
        program: &MatchProgram,
        (keys, after): (TreeKeys, Option<Term>),
    ) -> Result<(TreeScanEnd, usize), EtsError> {
        let true_atom = Term::atom(global_true());
        let self_ = c_p.proc_ptr();
        let mut count = 0;
        let end = self.tree_scan(keys, true, after, TREE_SELECT_ITERATIONS, |object| {
            object.with_term_for_filter(self.keypos(), crate::db::TREE_DBTERM_OFFSET, |term| {
                program.run_temporary((Some(&mut *c_p), self_), (term, &[]), |result| {
                    count += usize::from(result == Some(true_atom));
                    Ok(false)
                })
            })
        })?;
        Ok((end, count))
    }
}

// The select entries `db_tree` and `db_catree` share in `tb->common.meth`, with their
// continuations; the root or CA-tree iterator is picked from the table as erts passes
// `&tbl->tree` or a `CATreeRootIterator` to the `*_tree_common` functions.

/// The state of a select over an ordered table.
// Port of erts/emulator/beam/erl_db_tree.c (struct select_context), OTP-29.1.1.
struct TreeSelectContext {
    keys: TreeKeys,
    last_key: Option<Term>,
    end_condition: Term,
    accum: Term,
    got: usize,
    /// The match program reference of a resumed call.
    reference: Option<Term>,
    program: MatchProgram,
    chunk: usize,
    reverse: bool,
}

impl TreeSelectContext {
    fn new(program: MatchProgram, keys: TreeKeys, chunk: usize, reverse: bool) -> Self {
        Self {
            keys,
            last_key: None,
            end_condition: Term::NIL,
            accum: Term::NIL,
            got: 0,
            reference: None,
            program,
            chunk,
            reverse,
        }
    }
}

/// Decode a select continuation of an ordered table: an 8-tuple.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_continue_tree_common), OTP-29.1.1.
fn decode_select_continuation(tuple: arinsal_term::raw::Tuple<'_>) -> Option<TreeSelectContext> {
    if tuple.arity() != 8 {
        return None;
    }
    let chunk = tuple.get(3)?.as_small()?;
    let reverse = tuple.get(6)?.as_small()?;
    let got = tuple.get(7)?.as_small()?;
    let reference = tuple.get(4)?;
    let program = MatchProgram::from_reference(reference)?;
    if chunk < 0 || got < 0 {
        return None;
    }
    Some(TreeSelectContext {
        keys: TreeKeys::Unbound,
        got: got as usize,
        reference: Some(reference),
        program,
        chunk: chunk as usize,
        reverse: reverse != 0,
        end_condition: tuple.get(2)?,
        last_key: tuple.get(1),
        accum: hash_select::continuation_list(tuple.get(5)?)?,
    })
}

/// Decode a count, delete or replace trap: `{Tid, LastKey, EndCondition, MatchProgram, Got}`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_count_continue_tree_common,
// db_select_delete_continue_tree_common, db_select_replace_continue_tree_common), OTP-29.1.1.
fn decode_count_continuation(tuple: arinsal_term::raw::Tuple<'_>) -> Option<TreeSelectContext> {
    if tuple.arity() != 5 {
        return None;
    }
    let reference = tuple.get(3)?;
    Some(TreeSelectContext {
        keys: TreeKeys::Unbound,
        got: hash_select::continuation_count(tuple.get(4)?)?,
        reference: Some(reference),
        program: MatchProgram::from_reference(reference)?,
        chunk: 0,
        reverse: false,
        end_condition: tuple.get(2)?,
        last_key: tuple.get(1),
        accum: Term::NIL,
    })
}

/// `{Tid, Key, End, Chunk, MatchProgram, Accum, Reverse, Got}`, the accumulator newest first.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_chunk_tree_common, db_select_tree_common),
// OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn select_continuation<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    reference: Term,
    chunk: usize,
    reverse: bool,
    key: &SavedKey,
    end_condition: Term,
    (list, got): (Term, usize),
) -> Option<Term> {
    let key = copy_term(key.term(), heap);
    Some(TermBuilder::new(heap).tuple(&[
        tid,
        key,
        end_condition,
        Term::small(chunk as i64)?,
        reference,
        list,
        Term::small(i64::from(reverse))?,
        Term::small(got as i64)?,
    ]))
}

/// `{Tid, Key, End, MatchProgram, Got}`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_count_tree_common,
// db_select_count_continue_tree_common), OTP-29.1.1.
fn count_continuation<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    reference: Term,
    key: &SavedKey,
    end_condition: Term,
    got: usize,
) -> Term {
    let key = copy_term(key.term(), heap);
    let got = TermBuilder::new(heap).int_from_i128(got as i128);
    TermBuilder::new(heap).tuple5(tid, key, end_condition, reference, got)
}

/// One select or select_count cycle and the result or trap it ends with.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_tree_common, db_select_chunk_tree_common,
// db_select_continue_tree_common, db_select_count_tree_common,
// db_select_count_continue_tree_common), OTP-29.1.1.
fn select_tree_traverse(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    ctx: &TreeSelectContext,
    count: bool,
) -> Result<Term, EtsError> {
    use crate::natives::bif::bump_reds;
    let program = &ctx.program;
    let chunk = ctx.chunk;
    let backwards = ctx.reverse != (chunk == 0);
    let (end, accum, got) = if count {
        tb.select_count_tree_cycle(p, program, (ctx.keys, ctx.last_key))
            .map(|(end, counted)| (end, Term::NIL, ctx.got + counted))
    } else {
        tb.select_tree_cycle(
            p,
            program,
            backwards,
            (ctx.keys, ctx.last_key),
            (chunk, ctx.got, ctx.accum),
        )
    }?;
    bump_reds(
        p,
        (TREE_SELECT_ITERATIONS - end.iterations_left).clamp(0, i32::MAX as isize) as i32,
    );
    let page_full = chunk > 0 && got == chunk;
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let eot = Term::atom(atoms::EOT);
    let mut continuation = eot;
    if let Some(key) = &end.resume_key
        && (page_full
            || ctx.reference.is_none()
            || !past_end_condition(ctx.end_condition, backwards, key.term()))
    {
        let bound = if ctx.reference.is_some() {
            ctx.end_condition
        } else {
            copy_term(end.end_condition, &mut heap)
        };
        let reference = ctx
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let (term, export) = if count {
            let term = count_continuation(&mut heap, tid, reference, key, bound, got);
            (term, crate::natives::erl_db::ets_count_trap_export())
        } else {
            let term = select_continuation(
                &mut heap,
                tid,
                reference,
                chunk,
                ctx.reverse,
                key,
                bound,
                if page_full {
                    (Term::NIL, 0)
                } else {
                    (accum, got)
                },
            )
            .ok_or(EtsError::BadArg)?;
            (
                term,
                crate::bif_table::trap_export(crate::bif_table::BIF_ETS_SELECT_1),
            )
        };
        if !page_full {
            return Ok(crate::natives::bif::erts_bif_prep_trap_ret(
                p,
                export,
                &[term],
            ));
        }
        continuation = term;
    }
    if count {
        return Ok(TermBuilder::new(&mut heap).int_from_i128(got as i128));
    }
    if chunk == 0 {
        return Ok(accum);
    }
    if got == 0 {
        return Ok(eot);
    }
    if end.key_bound {
        return Ok(TermBuilder::new(&mut heap).tuple2(accum, eot));
    }
    Ok(crate::natives::bif::erts_bif_prep_trap_ret(
        p,
        crate::natives::ets::ets_reverse_export(),
        &[accum, Term::NIL, continuation],
    ))
}

/// `db_select_chunk` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_chunk_tree, db_select_chunk_tree_common)
// and erl_db_catree.c (db_select_chunk_catree), OTP-29.1.1.
pub(super) fn db_select_chunk_tree_common(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    pattern: Term,
    chunk_size: usize,
    reverse: bool,
    _safety: IterSafety,
) -> Result<Term, EtsError> {
    let (program, keys) = analyze_pattern(tb.keypos(), pattern, false)?;
    if matches!(keys, TreeKeys::Impossible) {
        return Ok(if chunk_size > 0 {
            Term::atom(atoms::EOT)
        } else {
            Term::NIL
        });
    }
    let ctx = TreeSelectContext::new(program, keys, chunk_size, reverse);
    select_tree_traverse(p, tb, tid, &ctx, false)
}

/// `db_select` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_tree, db_select_tree_common) and
// erl_db_catree.c (db_select_catree), OTP-29.1.1.
pub(super) fn db_select_tree_common(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    pattern: Term,
    reverse: bool,
    safety: IterSafety,
) -> Result<Term, EtsError> {
    db_select_chunk_tree_common(p, tb, tid, pattern, 0, reverse, safety)
}

/// `db_select_continue` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_continue_tree,
// db_select_continue_tree_common) and erl_db_catree.c (db_select_continue_catree), OTP-29.1.1.
pub(super) fn db_select_continue_tree_common(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    continuation: Term,
    _safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    let tuple = hash_select::continuation_tuple(continuation)?;
    let ctx = decode_select_continuation(tuple).ok_or(EtsError::BadArg)?;
    let tid = tuple.get(0).ok_or(EtsError::BadArg)?;
    select_tree_traverse(p, tb, tid, &ctx, false)
}

/// `db_select_count` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_count_tree, db_select_count_tree_common)
// and erl_db_catree.c (db_select_count_catree), OTP-29.1.1.
pub(super) fn db_select_count_tree_common(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    tid: Term,
    pattern: Term,
    _safety: IterSafety,
) -> Result<Term, EtsError> {
    let (program, keys) = analyze_pattern(tb.keypos(), pattern, false)?;
    if matches!(keys, TreeKeys::Impossible) {
        return Term::small(0).ok_or(EtsError::BadArg);
    }
    let ctx = TreeSelectContext::new(program, keys, 0, false);
    select_tree_traverse(p, tb, tid, &ctx, true)
}

/// `db_select_count_continue` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_count_continue_tree,
// db_select_count_continue_tree_common) and erl_db_catree.c (db_select_count_continue_catree),
// OTP-29.1.1.
pub(super) fn db_select_count_continue_tree_common(
    p: &mut crate::CP<'_>,
    tb: &TableReadGuard<'_>,
    continuation: Term,
    _safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    let tuple = hash_select::continuation_tuple(continuation)?;
    let ctx = decode_count_continuation(tuple).ok_or(EtsError::BadArg)?;
    let tid = tuple.get(0).ok_or(EtsError::BadArg)?;
    select_tree_traverse(p, tb, tid, &ctx, true)
}

/// One select_delete or select_replace cycle and the result or trap it ends with.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_tree_common,
// db_select_delete_continue_tree_common, db_select_replace_tree_common,
// db_select_replace_continue_tree_common), OTP-29.1.1.
fn select_modify_tree_traverse(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    ctx: &TreeSelectContext,
    operation: SelectModify,
) -> Result<Term, EtsError> {
    use crate::natives::bif::bump_reds;
    let program = &ctx.program;
    let after = ctx.last_key.map(|key| (key, ctx.end_condition));
    let (end, end_condition) = match tb {
        TableGuard::Read(tb) => {
            tb.tree_modify_cycle_shared(p, program, operation, (ctx.keys, after))
        }
        TableGuard::Write(tb) => tb.tree_modify_cycle(p, program, operation, (ctx.keys, after)),
    }?;
    let changed = end.changed;
    let total = ctx.got + changed;
    let used = TREE_SELECT_ITERATIONS - end.iterations_left;
    let charge = if end.key_bound {
        0
    } else if operation == SelectModify::Replace {
        (used + changed.min(2000) as isize).min(2000)
    } else {
        used
    };
    bump_reds(p, charge.clamp(0, i32::MAX as isize) as i32);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    if let Some(key) = end.resume_key {
        let reference = ctx
            .reference
            .unwrap_or_else(|| program.reference(&mut heap));
        let end = if ctx.reference.is_some() {
            end_condition
        } else {
            copy_term(end_condition, &mut heap)
        };
        let continuation = count_continuation(&mut heap, tid, reference, &key, end, total);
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
    Ok(TermBuilder::new(&mut heap).int_from_i128(total as i128))
}

fn db_select_modify_tree_common(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    pattern: Term,
    operation: SelectModify,
) -> Result<Term, EtsError> {
    let (program, keys) =
        analyze_pattern(tb.keypos(), pattern, operation == SelectModify::Replace)?;
    if matches!(keys, TreeKeys::Impossible) {
        return Term::small(0).ok_or(EtsError::BadArg);
    }
    let ctx = TreeSelectContext::new(program, keys, 0, false);
    select_modify_tree_traverse(p, tb, tid, &ctx, operation)
}

fn db_select_modify_continue_tree_common(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    continuation: Term,
    operation: SelectModify,
) -> Result<Term, EtsError> {
    let tuple = hash_select::continuation_tuple(continuation)?;
    let ctx = decode_count_continuation(tuple).ok_or(EtsError::BadArg)?;
    let tid = tuple.get(0).ok_or(EtsError::BadArg)?;
    select_modify_tree_traverse(p, tb, tid, &ctx, operation)
}

/// `db_select_delete` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_tree,
// db_select_delete_tree_common) and erl_db_catree.c (db_select_delete_catree), OTP-29.1.1.
pub(super) fn db_select_delete_tree_common(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    pattern: Term,
    _safety: IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_tree_common(p, tb, tid, pattern, SelectModify::Delete)
}

/// `db_select_delete_continue` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_delete_continue_tree,
// db_select_delete_continue_tree_common) and erl_db_catree.c
// (db_select_delete_continue_catree), OTP-29.1.1.
pub(super) fn db_select_delete_continue_tree_common(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    continuation: Term,
    _safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_continue_tree_common(p, tb, continuation, SelectModify::Delete)
}

/// `db_select_replace` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_replace_tree,
// db_select_replace_tree_common) and erl_db_catree.c (db_select_replace_catree), OTP-29.1.1.
pub(super) fn db_select_replace_tree_common(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    tid: Term,
    pattern: Term,
    _safety: IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_tree_common(p, tb, tid, pattern, SelectModify::Replace)
}

/// `db_select_replace_continue` of `db_tree` and `db_catree`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_replace_continue_tree,
// db_select_replace_continue_tree_common) and erl_db_catree.c
// (db_select_replace_continue_catree), OTP-29.1.1.
pub(super) fn db_select_replace_continue_tree_common(
    p: &mut crate::CP<'_>,
    tb: &mut TableGuard<'_>,
    continuation: Term,
    _safety_p: &mut IterSafety,
) -> Result<Term, EtsError> {
    db_select_modify_continue_tree_common(p, tb, continuation, SelectModify::Replace)
}
