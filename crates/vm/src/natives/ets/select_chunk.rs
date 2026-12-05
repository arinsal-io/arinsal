//! The continuations of `ets:select/3`, `match/3`, `match_object/3`, `select_reverse/3` and
//! their `select/1` family: decoding a continuation the caller hands in, building the one a
//! call returns and the results of a chunk.
//!
//! Port of erts/emulator/beam/erl_db_hash.c (db_select_continue_hash,
//! select_chunk_on_loop_ended, select_chunk_continue_on_loop_ended) and erl_db_tree.c
//! (db_select_continue_tree_common, db_select_chunk_tree_common, ets_select_reverse),
//! OTP-29.1.1.

use crate::db::match_spec::MatchProgram;
use crate::db::{IterSafety, SavedKey};
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{HeapAlloc, Term, TermBuilder, copy_term};

// Port of erts/emulator/beam/erl_db_hash.c (select_chunk_context_t), OTP-29.1.1.
pub(super) struct HashSelectContext {
    pub(super) slot: Option<usize>,
    pub(super) matches: Term,
    pub(super) got: usize,
    pub(super) safety: Option<IterSafety>,
    pub(super) reference: Option<Term>,
    pub(super) program: MatchProgram,
    pub(super) chunk: usize,
}

// Port of erts/emulator/beam/erl_db_tree.c (select_context), OTP-29.1.1.
pub(super) struct TreeSelectContext {
    pub(super) last_key: Option<Term>,
    pub(super) end_condition: Term,
    pub(super) accum: Term,
    pub(super) got: usize,
    pub(super) reference: Option<Term>,
    pub(super) program: MatchProgram,
    pub(super) chunk: usize,
    pub(super) reverse: bool,
}

fn small(term: Term) -> Option<i64> {
    term.as_small()
}

/// Decode the continuation of a hash table: a 6-tuple, or a 7-tuple trap continuation.
// Port of erts/emulator/beam/erl_db_hash.c, db_select_continue_hash, OTP-29.1.1.
pub(super) fn decode_hash(tuple: Tuple<'_>) -> Option<HashSelectContext> {
    let safety = match tuple.arity() {
        6 => None,
        7 => Some(decode_safety(tuple.get(6)?)?),
        _ => return None,
    };
    let slot = small(tuple.get(1)?)?;
    let chunk = small(tuple.get(2)?)?;
    let got = small(tuple.get(5)?)?;
    if chunk < 0 || got < 0 {
        return None;
    }
    let reference = tuple.get(3)?;
    let program = MatchProgram::from_reference(reference)?;
    Some(HashSelectContext {
        got: got as usize,
        safety,
        reference: Some(reference),
        program,
        chunk: chunk as usize,
        slot: Some(if slot < 0 { usize::MAX } else { slot as usize }),
        matches: accumulator(tuple.get(4)?)?,
    })
}

fn accumulator(list: Term) -> Option<Term> {
    if list != Term::NIL && list.classify() != arinsal_term::TermKind::List {
        return None;
    }
    Some(list)
}

/// `make_small(ctx->safety)` of a trap continuation.
fn decode_safety(term: Term) -> Option<IterSafety> {
    match small(term) {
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

/// Decode a simple hash trap continuation: `{Tid, Slot, MatchProgram, Got, Safety}`.
// Port of erts/emulator/beam/erl_db_hash.c (unpack_simple_continuation), OTP-29.1.1.
pub(super) fn decode_count(tuple: Tuple<'_>) -> Option<HashSelectContext> {
    if tuple.arity() != 5 {
        return None;
    }
    let got = count(tuple.get(3)?)?;
    let slot = small(tuple.get(1)?)?;
    let reference = tuple.get(2)?;
    Some(HashSelectContext {
        got,
        safety: Some(decode_safety(tuple.get(4)?)?),
        reference: Some(reference),
        program: MatchProgram::from_reference(reference)?,
        chunk: 0,
        slot: Some(if slot < 0 { usize::MAX } else { slot as usize }),
        matches: Term::NIL,
    })
}

/// Decode a tree count trap: `{Tid, LastKey, EndCondition, MatchProgram, Got}`.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_count_continue_tree_common), OTP-29.1.1.
pub(super) fn decode_tree_count(tuple: Tuple<'_>) -> Option<TreeSelectContext> {
    if tuple.arity() != 5 {
        return None;
    }
    let reference = tuple.get(3)?;
    Some(TreeSelectContext {
        got: count(tuple.get(4)?)?,
        reference: Some(reference),
        program: MatchProgram::from_reference(reference)?,
        chunk: 0,
        reverse: false,
        end_condition: tuple.get(2)?,
        last_key: tuple.get(1),
        accum: Term::NIL,
    })
}

fn count(got: Term) -> Option<usize> {
    small(got)
        .map(i128::from)
        .or_else(|| arinsal_term::raw::bignum_to_i128(got))
        .and_then(|value| usize::try_from(value).ok())
}

/// Decode the continuation of an ordered table: an 8-tuple.
// Port of erts/emulator/beam/erl_db_tree.c, db_select_continue_tree_common, OTP-29.1.1.
pub(super) fn decode_tree(tuple: Tuple<'_>) -> Option<TreeSelectContext> {
    if tuple.arity() != 8 {
        return None;
    }
    let chunk = small(tuple.get(3)?)?;
    let reverse = small(tuple.get(6)?)?;
    let got = small(tuple.get(7)?)?;
    let reference = tuple.get(4)?;
    let program = MatchProgram::from_reference(reference)?;
    if chunk < 0 || got < 0 {
        return None;
    }
    Some(TreeSelectContext {
        got: got as usize,
        reference: Some(reference),
        program,
        chunk: chunk as usize,
        reverse: reverse != 0,
        end_condition: tuple.get(2)?,
        last_key: tuple.get(1),
        accum: accumulator(tuple.get(5)?)?,
    })
}

/// Read the continuation directly from the BIF argument for the duration of the call.
// Port of erts/emulator/beam/erl_db.c (ets_select_trap_1, ets_select1), OTP-29.1.1.
pub(super) fn continuation_tuple<'h>(term: Term) -> Option<Tuple<'h>> {
    let tuple = Tuple::try_from(term).ok()?;
    if tuple.arity() == 0 {
        return None;
    }
    Some(tuple)
}

/// The result of a hash traversal whose buckets are exhausted or whose chunk filled.
///
/// `held` are the results in visit order, `slot` the next bucket (`None` at the end of the
/// table) and `continued` whether a continuation was resumed. The result is the list or the
/// pair with the new continuation.
// Port of erts/emulator/beam/erl_db_hash.c, select_chunk_on_loop_ended and
// select_chunk_continue_on_loop_ended, OTP-29.1.1.
pub(super) fn hash_loop_ended<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    program: &MatchProgram,
    chunk: usize,
    (mut matches, got): (Term, usize),
    slot: Option<usize>,
    previous_reference: Option<Term>,
) -> Option<Term> {
    // Port of select_chunk_on_loop_ended and select_chunk_continue_on_loop_ended in
    // erts/emulator/beam/erl_db_hash.c, OTP-29.1.1. Matches were already consed during traversal.
    let rest_size = got.saturating_sub(chunk);
    let mut rest = Term::NIL;
    if rest_size != 0 {
        if previous_reference.is_some() {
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
        let reference = previous_reference.unwrap_or_else(|| program.reference(heap));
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
        let pair = TermBuilder::new(heap)
            .tuple(&[matches, continuation])
            .ok()?;
        return Some(pair);
    }
    if matches != Term::NIL {
        let pair = TermBuilder::new(heap)
            .tuple(&[matches, Term::atom(arinsal_term::atoms::EOT)])
            .ok()?;
        return Some(pair);
    }
    Some(Term::atom(arinsal_term::atoms::EOT))
}

/// The continuation a trapped hash traversal passes to `ets:select_trap/1`: `{Tid, Slot,
/// Chunk, MatchProgram, MatchList, Got, Safety}`, the list newest first.
// Port of erts/emulator/beam/erl_db_hash.c (select_chunk_on_trap), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn hash_trap_continuation<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    reference: Term,
    slot: usize,
    chunk: usize,
    (list, got): (Term, usize),
    safety: IterSafety,
) -> Option<Term> {
    TermBuilder::new(heap)
        .tuple(&[
            tid,
            Term::small(if slot == usize::MAX { -1 } else { slot as i64 })?,
            Term::small(chunk as i64)?,
            reference,
            list,
            Term::small(got as i64)?,
            Term::small(encode_safety(safety))?,
        ])
        .ok()
}

/// The continuation an ordered table's traversal passes to `ets:select/1`: `{Tid, Key, End,
/// Chunk, MatchProgram, Accum, Reverse, Got}`, the accumulator newest first.
// Port of erts/emulator/beam/erl_db_tree.c (db_select_chunk_tree_common, db_select_tree_common),
// OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn tree_continuation<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    reference: Term,
    chunk: usize,
    reverse: bool,
    key: &SavedKey,
    end_condition: Term,
    (list, got): (Term, usize),
) -> Option<Term> {
    let key = copy_term(key.term(), heap).ok()?;
    TermBuilder::new(heap)
        .tuple(&[
            tid,
            key,
            end_condition,
            Term::small(chunk as i64)?,
            reference,
            list,
            Term::small(i64::from(reverse))?,
            Term::small(got as i64)?,
        ])
        .ok()
}

// Port of erts/emulator/beam/erl_db_tree.c (db_select_count_tree_common;
// db_select_count_continue_tree_common), OTP-29.1.1.
pub(super) fn tree_count_continuation<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    reference: Term,
    key: &SavedKey,
    end_condition: Term,
    got: usize,
) -> Option<Term> {
    let key = copy_term(key.term(), heap).ok()?;
    let got = TermBuilder::new(heap).int_from_i128(got as i128);
    TermBuilder::new(heap)
        .tuple(&[tid, key, end_condition, reference, got])
        .ok()
}

/// The continuation of a simple hash trap: `{Tid, Slot, MatchProgram, Got, Safety}`.
// Port of erts/emulator/beam/erl_db_hash.c (on_simple_trap), OTP-29.1.1.
pub(super) fn count_trap_continuation<H: HeapAlloc>(
    heap: &mut H,
    tid: Term,
    reference: Term,
    slot: usize,
    got: usize,
    safety: IterSafety,
) -> Option<Term> {
    let slot = Term::small(if slot == usize::MAX { -1 } else { slot as i64 })?;
    let got = TermBuilder::new(heap).int_from_i128(got as i128);
    TermBuilder::new(heap)
        .tuple(&[
            tid,
            slot,
            reference,
            got,
            Term::small(encode_safety(safety))?,
        ])
        .ok()
}
