//! Budgeted traversal of ordered tables for `select`, `match`, `match_object` and
//! `select_count`.
//!
//! The VM drives one cycle per call of [`Table::tree_scan`] and keeps what a trapped call
//! resumes from: the key of the last object visited, the count and the results so far.

use super::*;
use match_spec::{MatchProgram, TreeKeys, cmp_partly_bound};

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
        let mut heap = VecHeap::new();
        let term = copy_term(key, &mut heap)?;
        Ok(Self { heap, term })
    }

    /// The key.
    pub fn term(&self) -> Term {
        let _keep_live = &self.heap;
        self.term
    }
}

/// Where a trapped traversal resumes.
pub enum ScanPosition {
    /// The next bucket of a hash table.
    Slot(usize),
    /// The key of the last object an ordered table traversal visited.
    After(SavedKey),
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
}

impl Table {
    /// Whether the table is an ordered_set, with or without write concurrency.
    pub fn is_ordered(&self) -> bool {
        matches!(self.storage, Storage::Ordered(_) | Storage::CATree(_))
    }

    /// Run one bounded ordered-table `select_delete` or `select_replace` cycle.
    // Port of erts/emulator/beam/erl_db_tree.c (traverse_backwards,
    // traverse_update_backwards, doit_select_delete, doit_select_replace), OTP-29.1.1.
    pub fn tree_modify_cycle(
        &mut self,
        program: &MatchProgram,
        operation: SelectModify,
        continuation: Option<(Term, Term)>,
    ) -> Result<(TreeModifyEnd, Term), EtsError> {
        if continuation.is_none()
            && operation == SelectModify::Replace
            && !program.keeps_key(self.options.keypos)
        {
            return Err(EtsError::BadArg);
        }
        let keypos = self.options.keypos;
        let compressed = self.options.compressed;
        let keys = if continuation.is_some() {
            TreeKeys::Unbound
        } else {
            program.tree_keys(keypos)
        };
        let (after, end_condition) = match continuation {
            Some((key, end)) => (Some(key), end),
            None => (None, keys.end_condition(true)),
        };
        if matches!(keys, TreeKeys::Impossible) {
            return Ok((
                TreeModifyEnd {
                    iterations_left: TREE_SELECT_ITERATIONS,
                    resume_key: None,
                    changed: 0,
                    key_bound: false,
                },
                end_condition,
            ));
        }
        let bound_key = match keys {
            TreeKeys::Bound(key) => Some(key),
            _ => None,
        };
        let mut runner = program.runner();
        let true_atom = Term::atom(global_true());
        let mut evaluate = |object: &StoredTerm| {
            object.with_term_for_filter(keypos, |term, _| {
                runner.run_temporary(term, |result| {
                    Ok(match (operation, result) {
                        (SelectModify::Delete, Some(result)) if result == true_atom => {
                            catree::SelectModifyAction::Delete
                        }
                        (SelectModify::Replace, Some(result)) => {
                            catree::SelectModifyAction::Replace(StoredTerm::copy_for_table(
                                result, compressed, keypos, 3,
                            )?)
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
        let mut end = match &mut self.storage {
            Storage::Ordered(root) => root.traverse_modify(
                keypos,
                operation,
                (bound_key, after),
                |key| upper.is_none_or(|upper| cmp_partly_bound(upper, key) >= 0),
                visit,
            )?,
            Storage::CATree(tree) => {
                tree.traverse_modify(operation, (bound_key, after, upper), visit)?
            }
            Storage::Hash(_) => return Err(EtsError::BadArg),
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
        program: &MatchProgram,
        backwards: bool,
        after: Option<Term>,
        budget: isize,
        mut visit: impl FnMut(&StoredTerm) -> Result<bool, EtsError>,
    ) -> Result<TreeScanEnd, EtsError> {
        let keypos = self.options.keypos;
        let keys = if after.is_some() {
            TreeKeys::Unbound
        } else {
            program.tree_keys(keypos)
        };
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
                self.try_for_matching(key, |object| visit(object).map(|_| ()))?;
                return Ok(end);
            }
            _ => {}
        }
        let start = match keys {
            TreeKeys::Partial { least, most } => Some(if backwards { most } else { least }),
            _ => None,
        };
        let eligible = |key: Term| -> bool {
            match (after, start) {
                (Some(cursor), _) => {
                    let order = cmp(key, cursor);
                    if backwards {
                        order == Ordering::Less
                    } else {
                        order == Ordering::Greater
                    }
                }
                (None, Some(bound)) => {
                    if backwards {
                        cmp_partly_bound(bound, key) >= 0
                    } else {
                        cmp_partly_bound(bound, key) <= 0
                    }
                }
                (None, None) => true,
            }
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
        match &self.storage {
            Storage::Ordered(root) => {
                Node::scan_with_stack(root, backwards, &eligible, keypos, &mut step)?;
            }
            Storage::CATree(tree) => {
                tree.scan_where(backwards, (after, start), &eligible, &mut step)?;
            }
            Storage::Hash(_) => return Err(EtsError::BadArg),
        }
        Ok(end)
    }

    /// Run the ordered match traversal, consing each result onto its accumulator.
    // Port of erts/emulator/beam/erl_db_tree.c (doit_select, doit_select_chunk), OTP-29.1.1.
    pub fn db_select_tree<H: HeapAlloc>(
        &self,
        program: &MatchProgram,
        backwards: bool,
        after: Option<Term>,
        chunk: (usize, usize, Term),
        dst: &mut H,
    ) -> Result<(TreeScanEnd, Term, usize), EtsError> {
        self.db_select_tree_with_context(
            program,
            backwards,
            after,
            chunk,
            dst,
            &match_spec::EmptyContext,
        )
    }

    pub(crate) fn db_select_tree_with_context<H: HeapAlloc, C: match_spec::MatchContext>(
        &self,
        program: &MatchProgram,
        backwards: bool,
        after: Option<Term>,
        (chunk_size, mut got, mut accum): (usize, usize, Term),
        dst: &mut H,
        context: &C,
    ) -> Result<(TreeScanEnd, Term, usize), EtsError> {
        let mut runner = program.runner();
        let end = self.tree_scan(
            program,
            backwards,
            after,
            TREE_SELECT_ITERATIONS,
            |object| {
                object.with_term_for_filter(self.options.keypos, |term, stored| {
                    if let Some(result) =
                        runner.run_with_context_sized(term, dst, context, stored, None)?
                    {
                        accum = TermBuilder::new(dst).cons(result, accum);
                        if chunk_size != 0 {
                            got += 1;
                        }
                    }
                    Ok(chunk_size != 0 && got == chunk_size)
                })
            },
        )?;
        Ok((end, accum, got))
    }

    /// One `select_count` cycle: the objects the program selected and where the cycle ended.
    // Port of erts/emulator/beam/erl_db_tree.c, doit_select_count, OTP-29.1.1.
    pub fn db_select_count_tree(
        &self,
        program: &MatchProgram,
        after: Option<Term>,
    ) -> Result<(TreeScanEnd, usize), EtsError> {
        self.db_select_count_tree_budget(program, after, TREE_SELECT_ITERATIONS)
    }

    pub(crate) fn db_select_count_tree_budget(
        &self,
        program: &MatchProgram,
        after: Option<Term>,
        budget: isize,
    ) -> Result<(TreeScanEnd, usize), EtsError> {
        let true_atom = Term::atom(global_true());
        let mut runner = program.runner();
        let mut count = 0;
        let end = self.tree_scan(program, true, after, budget, |object| {
            object.with_term_for_filter(self.options.keypos, |term, _| {
                runner.run_temporary(term, |result| {
                    count += usize::from(result == Some(true_atom));
                    Ok(false)
                })
            })
        })?;
        Ok((end, count))
    }
}
