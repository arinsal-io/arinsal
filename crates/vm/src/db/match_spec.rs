//! Match specification compilation and execution, independent of ETS storage.
//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use crate::db::{EtsError, StoredTerm};
use arinsal_arith::big;
use arinsal_term::message::HeapFragmentTerm;
use arinsal_term::{
    Atom, EStack, HeapAlloc, Identity, MagicBin, Term, TermBuilder, TermKind, VecHeap, atoms, cmp,
    copy_term, exact_eq, global_atoms,
};
use arinsal_thr_progress::InitOnceStatic;
use std::collections::HashMap;
mod dmc;
mod pam;
pub(crate) use pam::{MATCH_SET_EXCEPTION_TRACE, MATCH_SET_RETURN_TRACE};
pub(crate) use raw::ErtsMatchPseudoProcess;
mod raw;

/// One clause of the specification as written, kept for the key analysis.
struct Clause {
    head: Term,
    guards: Vec<Term>,
    body: Vec<Term>,
}

/// The key a clause head gives, for choosing the buckets of a hash table traversal.
pub(in crate::db) enum HeadKey {
    /// The head is a variable: every object can match.
    Variable,
    /// The head has a key that is not fully bound.
    Unbound,
    /// The head has no key (not a tuple, or too small).
    Missing,
    /// The head has a fully bound key.
    Bound(Term),
}

/// How the clause heads of a program name the key of an ordered table.
// Port of `enum ms_key_boundness` and `struct mp_info` in erts/emulator/beam/erl_db_tree.c,
// OTP-29.1.1.
pub(in crate::db) enum TreeKeys {
    /// No clause head can match any object.
    Impossible,
    /// Some clause matches any key.
    Unbound,
    /// Every key a clause names lies between `least` and `most`, both possibly partly bound.
    Partial { least: Term, most: Term },
    /// Every clause names the same fully bound key.
    Bound(Term),
}

/// An immutable match program reusable by ETS and tracing: a reference to its magic binary
/// (`Binary *`), so a clone is `MatchSetRef`.
#[derive(Clone)]
pub struct MatchProgram(MagicBin);

// Port of erts/emulator/beam/erl_db_util.h (MatchProg), OTP-29.1.1.
// The DMC words follow this header in the same magic binary.
#[repr(C)]
struct MatchProg {
    // Clauses point into this stable, private heap.
    heap: Box<VecHeap>,
    clauses: Vec<Clause>,
    num_bindings: u32,
    stack_need: u32,
    /// `prog->saved_program_buf` and `prog->saved_program`: the match specification of a
    /// tracing program, copied into a heap fragment the program owns; `NIL` otherwise.
    saved_program: HeapFragmentTerm,
    /// `prog->trace_session`: the key of the session the trace operations of the program act
    /// in, `0` for a program of no session.
    trace_session: u64,
}

const _: () = assert!(std::mem::size_of::<MatchProg>() == 56);

// Port of erts/emulator/beam/erl_db_util.c (erts_db_match_prog_destructor), OTP-29.1.1.
arinsal_term::magic_payload!(MatchProg => erts_db_match_prog_destructor);

/// `IsMatchProgBinary(bin)`, then `erts_match_prog_foreach_offheap(bin, func, arg)`: `func` of
/// the off-heap chain of each heap the program owns, the heap of its constants (`term_save`)
/// and then the copy of its match specification (`saved_program_buf`). `None` when `magic`
/// holds no match program, else the program's address.
// Port of erts/emulator/beam/erl_db_util.c:2133 (erts_match_prog_foreach_offheap), OTP-29.1.1.
pub(crate) fn erts_match_prog_foreach_offheap(
    magic: &arinsal_term::MagicRef,
    mut func: impl FnMut(usize),
) -> Option<usize> {
    let prog = magic.downcast_ref::<MatchProg>()?;
    func(prog.heap.off_heap_first());
    if let Some(first) = prog.saved_program.off_heap_first() {
        func(first);
    }
    Some(std::ptr::from_ref(prog) as usize)
}

/// The match pseudo process taken for one whole table traversal.
// Port of erts/emulator/beam/erl_db_hash.c (match_traverse reuses the process
// match state for each DbTerm), OTP-29.1.1.
pub(in crate::db) struct MatchRunner<'a> {
    program: &'a MatchProg,
    text: *const u64,
    mpsp: raw::MatchPseudoProcessPtr,
    /// `*return_flags` of the last run.
    return_flags: u32,
}

/// Match-spec dialect selected by `erlang:match_spec_test/3`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchDialect {
    /// ETS table match specifications.
    Table,
    /// Process tracing match specifications.
    Trace,
}

/// Execute a match spec with the `erlang:match_spec_test/3` return shape.
pub fn match_spec_test(
    c_p: &mut crate::CP<'_>,
    against: Term,
    specification: Term,
    dialect: MatchDialect,
) -> Result<Term, EtsError> {
    if dialect == MatchDialect::Trace
        && !matches!(against.classify(), TermKind::List | TermKind::Nil)
    {
        return Err(EtsError::BadArg);
    }
    let cflags = test_cflags(dialect == MatchDialect::Trace);
    let lint_res = db_match_set_lint(
        specification,
        cflags,
        &mut arinsal_term::ProcessHeapHandle(c_p.heap_mut()),
    )?;
    let program = match MatchProgram::compile_with_flags(specification, cflags) {
        Ok(program) => program,
        Err(_) => {
            return Ok(
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(c_p.heap_mut()))
                    .tuple2(Term::atom(arinsal_term::atoms::ERROR), lint_res),
            );
        }
    };
    let mut ret_flags = 0;
    let result = match dialect {
        MatchDialect::Trace => {
            let arguments = proper_list(against)?;
            // `save_cp = p->stop[0]; p->stop[0] = NIL;` so that `{caller}` is `undefined`.
            let saved = c_p.heap().stack_get(0);
            c_p.heap_mut().stack_set(0, Term::NIL);
            let result = program.run_trace(
                c_p,
                &arguments,
                pam::ERTS_PAM_IGNORE_TRACE_SILENT,
                &mut ret_flags,
            );
            if let Some(saved) = saved {
                c_p.heap_mut().stack_set(0, saved);
            }
            Some(result)
        }
        MatchDialect::Table => program.run_ets(c_p, against, &mut ret_flags)?,
    }
    .unwrap_or_else(|| truth(false));
    let dst = &mut arinsal_term::ProcessHeapHandle(c_p.heap_mut());
    let mut flags = Term::NIL;
    if ret_flags & pam::MATCH_SET_EXCEPTION_TRACE != 0 {
        flags = TermBuilder::new(&mut *dst)
            .cons(Term::atom(arinsal_term::atoms::EXCEPTION_TRACE), flags);
    }
    if ret_flags & pam::MATCH_SET_RETURN_TRACE != 0 {
        flags =
            TermBuilder::new(&mut *dst).cons(Term::atom(arinsal_term::atoms::RETURN_TRACE), flags);
    }
    Ok(TermBuilder::new(dst).tuple4(Term::atom(arinsal_term::atoms::OK), result, flags, lint_res))
}

/// The flags `match_spec_test` compiles with: no process state may change.
// Port of erts/emulator/beam/erl_db_util.c (match_spec_test), OTP-29.1.1.
fn test_cflags(trace: bool) -> u32 {
    if trace {
        dmc::DCOMP_TRACE
            | dmc::DCOMP_FAKE_DESTRUCTIVE
            | dmc::DCOMP_CALL_TRACE
            | dmc::DCOMP_ALLOW_TRACE_OPS
    } else {
        dmc::DCOMP_TABLE | dmc::DCOMP_FAKE_DESTRUCTIVE
    }
}

/// Compile with error information and return the error list `match_spec_test` reports.
// Port of erts/emulator/beam/erl_db_util.c (db_match_set_lint), OTP-29.1.1.
fn db_match_set_lint<H: HeapAlloc>(
    matchexpr: Term,
    cflags: u32,
    dst: &mut H,
) -> Result<Term, EtsError> {
    let mut err_info = dmc::DmcErrInfo::new();
    let mut stack_terms = [Term::NIL; 15];
    let mut stack_prefix = [false; 5];
    let mut heap_terms;
    let mut heap_prefix;

    'lint: {
        if matchexpr.classify() != TermKind::List {
            err_info.add_error(b"Match programs are not in a list.");
            break 'lint;
        }
        let mut num_heads = 0;
        let mut rest = matchexpr;
        while let Some((_, tail)) = cons(rest) {
            num_heads += 1;
            rest = tail;
        }
        if rest != Term::NIL {
            err_info.add_error(b"Match programs are not in a proper list.");
            break 'lint;
        }

        let (terms, prefix_flags) = if num_heads > 5 {
            heap_terms = vec![Term::NIL; num_heads * 3];
            heap_prefix = vec![false; num_heads];
            (&mut heap_terms[..], &mut heap_prefix[..])
        } else {
            (
                &mut stack_terms[..num_heads * 3],
                &mut stack_prefix[..num_heads],
            )
        };
        let (matches, terms) = terms.split_at_mut(num_heads);
        let (guards, bodies) = terms.split_at_mut(num_heads);

        let mut rest = matchexpr;
        let mut i = 0;
        while let Some((clause, tail)) = cons(rest) {
            let Some(triple) = tuple_view(clause).filter(|tuple| tuple.len() == 3) else {
                err_info.add_error(b"Match program part is not a tuple of arity 3.");
                break 'lint;
            };
            let head = triple.get(0).unwrap();
            prefix_flags[i] = false;
            let head = if cflags & dmc::DCOMP_TRACE != 0
                && matches!(head.classify(), TermKind::List | TermKind::Nil)
            {
                let mut len = 0;
                let mut rest = head;
                while let Some((_, tail)) = cons(rest) {
                    len += 1;
                    rest = tail;
                }
                if rest == Term::atom(arinsal_term::atoms::UNDERSCORE) {
                    prefix_flags[i] = true;
                } else if rest != Term::NIL {
                    err_info.add_term_error(
                        "Match expression part ",
                        head,
                        " is not a proper list.",
                    );
                    break 'lint;
                }
                let mut args = head;
                TermBuilder::new(dst).tuple_from_fn(len, |_| {
                    let (arg, tail) = cons(args).unwrap();
                    args = tail;
                    arg
                })
            } else {
                head
            };
            matches[i] = head;
            guards[i] = triple.get(1).unwrap();
            bodies[i] = triple.get(2).unwrap();
            rest = tail;
            i += 1;
        }

        let mut heap = VecHeap::new();
        let _ = dmc::db_match_compile(
            &mut heap,
            matches,
            guards,
            bodies,
            cflags,
            prefix_flags,
            Some(&mut err_info),
        );
    }
    err_info.format(dst)
}

/// `term == am_Underscore || db_is_variable(term) >= 0`.
// Port of erts/emulator/beam/erl_db_tree.c (do_cmp_partly_bound, key_given), OTP-29.1.1.
fn is_match_variable(term: Term) -> bool {
    term == Term::atom(atoms::UNDERSCORE) || variable(term).is_some()
}

/// Port of erts/emulator/beam/erl_db_tree.c (do_cmp_partly_bound), OTP-29.1.1.
fn do_cmp_partly_bound(a: Term, b: Term, done: &mut bool) -> isize {
    if is_match_variable(a) {
        *done = true;
        return 0;
    }
    if a == b {
        return 0;
    }
    match a.classify() {
        TermKind::List if b.classify() == TermKind::List => {
            let (mut a, mut b) = (a, b);
            loop {
                let (Some((ah, at)), Some((bh, bt))) = (cons(a), cons(b)) else {
                    return cmp(a, b);
                };
                let j = do_cmp_partly_bound(ah, bh, done);
                if j != 0 || *done {
                    return j;
                }
                if at == bt {
                    return 0;
                }
                if at.classify() != TermKind::List || bt.classify() != TermKind::List {
                    return do_cmp_partly_bound(at, bt, done);
                }
                a = at;
                b = bt;
            }
        }
        TermKind::Tuple if b.classify() == TermKind::Tuple => {
            let (Some(at), Some(bt)) = (tuple_view(a), tuple_view(b)) else {
                return cmp(a, b);
            };
            if at.len() != bt.len() {
                return if at.len() < bt.len() { -1 } else { 1 };
            }
            for (x, y) in at.iter().zip(bt.iter()) {
                let j = do_cmp_partly_bound(x, y, done);
                if j != 0 || *done {
                    return j;
                }
            }
            0
        }
        _ => cmp(a, b),
    }
}

/// Port of erts/emulator/beam/erl_db_tree.c (cmp_partly_bound), OTP-29.1.1.
pub(in crate::db) fn cmp_partly_bound(partly_bound_key: Term, bound_key: Term) -> isize {
    do_cmp_partly_bound(partly_bound_key, bound_key, &mut false)
}

/// Shared walk of `do_partly_bound_can_match_lesser/greater`; `lesser` picks the direction.
// Port of erts/emulator/beam/erl_db_tree.c and :4059, OTP-29.1.1.
fn do_partly_bound_can_match(a: Term, b: Term, lesser: bool, done: &mut bool) -> bool {
    let want = |order: isize| if lesser { order < 0 } else { order > 0 };
    if is_match_variable(a) {
        *done = true;
        return !is_match_variable(b);
    } else if is_match_variable(b) {
        *done = true;
        return false;
    }
    if a == b {
        return false;
    }
    match (a.classify(), b.classify()) {
        (TermKind::Tuple, TermKind::Tuple) => {
            let (Some(at), Some(bt)) = (tuple_view(a), tuple_view(b)) else {
                return false;
            };
            if at.len() != bt.len() {
                return (at.len() < bt.len()) == lesser;
            }
            for (x, y) in at.iter().zip(bt.iter()) {
                let j = do_partly_bound_can_match(x, y, lesser, done);
                if j || *done {
                    return j;
                }
            }
            false
        }
        (TermKind::List, TermKind::List) => {
            let (mut a, mut b) = (a, b);
            loop {
                let (Some((ah, at)), Some((bh, bt))) = (cons(a), cons(b)) else {
                    return false;
                };
                let j = do_partly_bound_can_match(ah, bh, lesser, done);
                if j || *done {
                    return j;
                }
                if at == bt {
                    return false;
                }
                if at.classify() != TermKind::List || bt.classify() != TermKind::List {
                    return do_partly_bound_can_match(at, bt, lesser, done);
                }
                a = at;
                b = bt;
            }
        }
        _ => {
            // Differing tags and same-tag scalars both reduce to CMP.
            let order = cmp(a, b);
            if order != 0 {
                *done = true;
            }
            want(order)
        }
    }
}

/// Whether `a` (a key pattern) can match a key lesser than `b`'s.
fn partly_bound_can_match_lesser(a: Term, b: Term) -> bool {
    do_partly_bound_can_match(a, b, true, &mut false)
}

/// Whether `a` (a key pattern) can match a key greater than `b`'s.
fn partly_bound_can_match_greater(a: Term, b: Term) -> bool {
    do_partly_bound_can_match(a, b, false, &mut false)
}

/// Port of erts/emulator/beam/erl_db_util.c (db_is_fully_bound), OTP-29.1.1.
/// Maps count as variable, like in erts.
fn is_fully_bound(term: Term) -> bool {
    match term.classify() {
        TermKind::List => {
            let mut rest = term;
            while let Some((head, tail)) = cons(rest) {
                if !is_fully_bound(head) {
                    return false;
                }
                rest = tail;
            }
            is_fully_bound(rest)
        }
        TermKind::Tuple => tuple_view(term).is_some_and(|items| items.iter().all(is_fully_bound)),
        TermKind::Map => false,
        _ => !is_match_variable(term),
    }
}

/// Port of erts/emulator/beam/erl_db_util.c (db_has_map), OTP-29.1.1.
fn has_map(term: Term) -> bool {
    match term.classify() {
        TermKind::Map => true,
        TermKind::List => {
            let mut rest = term;
            while let Some((head, tail)) = cons(rest) {
                if has_map(head) {
                    return true;
                }
                rest = tail;
            }
            has_map(rest)
        }
        TermKind::Tuple => tuple_view(term).is_some_and(|items| items.iter().any(has_map)),
        _ => false,
    }
}

fn proper_list(mut term: Term) -> Result<Vec<Term>, EtsError> {
    // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (dmc_list).
    let mut values = Vec::new();
    while term != Term::NIL {
        let (head, tail) = cons(term).ok_or(EtsError::BadArg)?;
        values.push(head);
        term = tail;
    }
    Ok(values)
}

/// Borrowed tuple view of a term held by a live source or program heap.
fn tuple_view<'a>(term: Term) -> Option<arinsal_term::TupleRef<'a>> {
    // SAFETY: every term handled here lives in the caller's source or program heap,
    // which stays pinned for the duration of the borrow.
    unsafe { term.tuple_ref() }
}

/// Head and tail of a list cell held by a live source or program heap.
fn cons(term: Term) -> Option<(Term, Term)> {
    // SAFETY: as for `tuple_view`.
    unsafe { term.cons_ref() }
}

fn tuple(term: Term) -> Result<Vec<Term>, EtsError> {
    // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (dmc_tuple).
    let view = tuple_view(term).ok_or(EtsError::BadArg)?;
    Ok(view.iter().collect())
}

fn variable(term: Term) -> Option<usize> {
    // Port of erts/emulator/beam/erl_db_util.c:3896 (db_is_variable), OTP-29.1.1.
    let text = global_atoms().text(term.as_atom()?)?;
    let digits = text.strip_prefix('$')?;
    if digits.is_empty()
        || (digits.starts_with('0') && digits.len() > 1)
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    digits.parse::<usize>().ok()
}

/// Stack kept free below the match-spec compiler's deepest frame.
// Port of erts/emulator/beam/erl_db_util.c (ERTS_DB_STACK_MARGIN), OTP-29.1.1.
const ERTS_DB_STACK_MARGIN: usize = std::mem::size_of::<usize>() * 1024;

static STACK_GUARD: InitOnceStatic<fn(usize) -> bool> = InitOnceStatic::new();

// Port of erts/emulator/beam/erl_db_util.c (db_initialize_util), OTP-29.1.1.
pub(in crate::db) fn db_initialize_util() {
    use arinsal_alloc::ethr;
    raw::match_pseudo_process_init();
    STACK_GUARD.init(
        if ethr::erts_check_if_stack_grows_downwards(ethr::stack_marker()) {
            stack_guard_downwards
        } else {
            stack_guard_upwards
        },
    );
}

/// Whether the native stack of the current thread is within `ERTS_DB_STACK_MARGIN` of
/// `limit` (`erts_get_stacklimit()`), at which point the compiler gives up with
/// `system_limit`.
pub(in crate::db) fn stack_guard(limit: usize) -> bool {
    STACK_GUARD.get()(limit)
}

// Port of erts/emulator/beam/erl_db_util.c (stack_guard_downwards), OTP-29.1.1.
#[inline(never)]
fn stack_guard_downwards(limit: usize) -> bool {
    use arinsal_alloc::ethr;
    ethr::erts_check_below_limit(
        ethr::stack_marker(),
        limit.wrapping_add(ERTS_DB_STACK_MARGIN),
    )
}

// Port of erts/emulator/beam/erl_db_util.c (stack_guard_upwards), OTP-29.1.1.
#[inline(never)]
fn stack_guard_upwards(limit: usize) -> bool {
    use arinsal_alloc::ethr;
    ethr::erts_check_above_limit(
        ethr::stack_marker(),
        limit.wrapping_sub(ERTS_DB_STACK_MARGIN),
    )
}

impl MatchProgram {
    #[inline]
    fn data(&self) -> &MatchProg {
        self.0
            .downcast_ref::<MatchProg>()
            .expect("match program binary")
    }

    // Port of erts/emulator/beam/erl_db_util.c (get_match_pseudo_process), OTP-29.1.1.
    pub(in crate::db) fn runner(&self, c_p: Option<&crate::Process>) -> MatchRunner<'_> {
        let program = self.data();
        let mpsp = raw::get_match_pseudo_process(
            c_p,
            program.num_bindings as usize + program.stack_need as usize,
        );
        let text = self
            .0
            .trailing_ptr::<MatchProg>(8)
            .expect("match program words")
            .cast::<u64>();
        MatchRunner {
            program,
            text,
            mpsp,
            return_flags: 0,
        }
    }

    /// Count external identities retained by a compiled program.
    pub fn external_identity_counts(&self) -> HashMap<(Atom, u32), usize> {
        let mut counts = HashMap::new();
        let mut pending = Vec::new();
        for clause in &self.data().clauses {
            pending.push(clause.head);
            pending.extend(clause.guards.iter().copied());
            pending.extend(clause.body.iter().copied());
        }
        while let Some(term) = pending.pop() {
            match term.classify() {
                TermKind::Pid | TermKind::Port | TermKind::Ref => match term.identity() {
                    Some(Identity::Pid { node, creation, .. })
                    | Some(Identity::Port { node, creation, .. })
                    | Some(Identity::Ref { node, creation, .. })
                        if node != arinsal_term::atoms::NONAME =>
                    {
                        *counts.entry((node, creation)).or_default() += 1;
                    }
                    _ => {}
                },
                TermKind::Tuple | TermKind::Record | TermKind::List => {
                    if let Some(items) = arinsal_term::term_sequence(term) {
                        pending.extend(items);
                    }
                }
                TermKind::Map => {
                    if let Some(pairs) = arinsal_term::record_map_pairs(term) {
                        pending.extend(pairs.into_iter().flat_map(|(key, value)| [key, value]));
                    }
                }
                _ => {}
            }
        }
        counts
    }

    /// Compile a match specification term, rejecting invalid or unsupported syntax.
    pub fn compile(specification: Term) -> Result<Self, EtsError> {
        Self::compile_with_flags(specification, dmc::DCOMP_TABLE)
    }

    /// The match specification a tracing program was compiled from, in the program's own
    /// heap fragment: valid while the program is referenced.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_get_source), OTP-29.1.1.
    pub fn source(&self) -> Term {
        self.data().saved_program.term()
    }

    /// Compile a trace pattern of `MFA` (`send`, `receive`, or a function): the program,
    /// then `copy_struct(matchexpr)` into `saved_program_buf`. `session` is
    /// `prog->trace_session`.
    // Port of erts/emulator/beam/erl_db_util.c:1178 (erts_match_set_compile_trace),
    // OTP-29.1.1.
    pub fn erts_match_set_compile_trace(
        matchexpr: Term,
        session: u64,
        mfa: Term,
    ) -> Result<Self, EtsError> {
        let flags = match mfa.as_atom() {
            Some(atoms::RECEIVE) => dmc::DCOMP_TRACE,
            Some(atoms::SEND) => dmc::DCOMP_TRACE | dmc::DCOMP_ALLOW_TRACE_OPS,
            _ => dmc::DCOMP_TRACE | dmc::DCOMP_CALL_TRACE | dmc::DCOMP_ALLOW_TRACE_OPS,
        };
        let mut heap = VecHeap::new();
        let copy = copy_term(matchexpr, &mut heap);
        Self::compile_in(heap, copy, flags, (matchexpr, session))
    }

    fn compile_with_flags(specification: Term, cflags: u32) -> Result<Self, EtsError> {
        let mut heap = VecHeap::new();
        let specification = copy_term(specification, &mut heap);
        Self::compile_in(heap, specification, cflags, (Term::NIL, 0))
    }

    /// Compile a specification that already lives in `heap`, which the program then owns.
    // Port of erts/emulator/beam/erl_db_util.c (db_match_set_compile), OTP-29.1.1.
    fn compile_in(
        mut heap: VecHeap,
        specification: Term,
        cflags: u32,
        (saved_program, trace_session): (Term, u64),
    ) -> Result<Self, EtsError> {
        let trace = cflags & dmc::DCOMP_TRACE != 0;
        if specification.classify() != TermKind::List {
            return Err(EtsError::BadArg);
        }
        let mut num_heads = 0;
        let mut rest = specification;
        while let Some((_, tail)) = cons(rest) {
            num_heads += 1;
            rest = tail;
        }
        if rest != Term::NIL {
            return Err(EtsError::BadArg);
        }

        let mut stack_terms = [Term::NIL; 15];
        let mut stack_prefix = [false; 5];
        let mut heap_terms;
        let mut heap_prefix;
        let (terms, prefix_flags) = if num_heads > 5 {
            heap_terms = vec![Term::NIL; num_heads * 3];
            heap_prefix = vec![false; num_heads];
            (&mut heap_terms[..], &mut heap_prefix[..])
        } else {
            (
                &mut stack_terms[..num_heads * 3],
                &mut stack_prefix[..num_heads],
            )
        };
        let (matches, terms) = terms.split_at_mut(num_heads);
        let (guards, bodies) = terms.split_at_mut(num_heads);

        let mut rest = specification;
        let mut i = 0;
        while let Some((clause, tail)) = cons(rest) {
            let triple = tuple_view(clause)
                .filter(|tuple| tuple.len() == 3)
                .ok_or(EtsError::BadArg)?;
            let head = triple.get(0).unwrap();
            prefix_flags[i] = false;
            let head = if trace && matches!(head.classify(), TermKind::List | TermKind::Nil) {
                let mut len = 0;
                let mut rest = head;
                while let Some((_, tail)) = cons(rest) {
                    len += 1;
                    rest = tail;
                }
                if rest == Term::atom(arinsal_term::atoms::UNDERSCORE) {
                    prefix_flags[i] = true;
                } else if rest != Term::NIL {
                    return Err(EtsError::BadArg);
                }
                let mut args = head;
                TermBuilder::new(&mut heap).tuple_from_fn(len, |_| {
                    let (arg, tail) = cons(args).unwrap();
                    args = tail;
                    arg
                })
            } else {
                head
            };
            matches[i] = head;
            guards[i] = triple.get(1).unwrap();
            bodies[i] = triple.get(2).unwrap();
            rest = tail;
            i += 1;
        }

        let compiled = dmc::db_match_compile(
            &mut heap,
            matches,
            guards,
            bodies,
            cflags,
            prefix_flags,
            None,
        )?;
        // Key analysis uses the specification before the compiler compacted its variables.
        let mut clauses = Vec::with_capacity(num_heads);
        let mut rest = specification;
        while let Some((clause, tail)) = cons(rest) {
            let triple = tuple_view(clause).unwrap();
            clauses.push(Clause {
                head: triple.get(0).unwrap(),
                guards: proper_list(triple.get(1).unwrap())?,
                body: proper_list(triple.get(2).unwrap())?,
            });
            rest = tail;
        }
        let payload = MatchProg {
            heap: Box::new(heap),
            clauses,
            num_bindings: compiled.num_bindings as u32,
            stack_need: compiled.stack_need as u32,
            saved_program: HeapFragmentTerm::new(saved_program),
            trace_session,
        };
        Ok(Self(raw::make_match_program(payload, &compiled.text)))
    }

    /// Opaque reference for the compiled program in a continuation term.
    // Port of erts/emulator/beam/erl_db_util.h (erts_db_make_match_prog_ref), OTP-29.1.1.
    pub fn reference<H: HeapAlloc>(&self, dst: &mut H) -> Term {
        TermBuilder::new(dst).magic_ref(self.0.clone())
    }

    /// Retain the compiled match program in a magic reference.
    // Port of erts/emulator/beam/erl_db_util.h (erts_db_get_match_prog_binary), OTP-29.1.1.
    pub fn from_reference(term: Term) -> Option<Self> {
        let owner = term.magic_owner()?;
        owner.downcast_ref::<MatchProg>()?;
        Some(Self(owner))
    }

    /// Run the first matching clause; its result is built on `c_p`.
    pub fn run(&self, c_p: &mut crate::CP<'_>, object: Term) -> Result<Option<Term>, EtsError> {
        self.run_ets(c_p, object, &mut 0)
    }

    /// Run `ets:match_spec_run/2` over a list of objects.
    pub fn run_many(
        &self,
        c_p: &mut crate::CP<'_>,
        objects: &[Term],
    ) -> Result<Vec<Term>, EtsError> {
        let mut results = Vec::new();
        for &object in objects {
            if let Some(result) = self.run(c_p, object)? {
                results.push(result);
            }
        }
        Ok(results)
    }

    /// Run a table program on `object` (`ERTS_PAM_COPY_RESULT`). `return_flags` receives the
    /// `MATCH_SET_*_TRACE` bits the run set.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_run_ets), OTP-29.1.1.
    pub fn run_ets(
        &self,
        c_p: &mut crate::CP<'_>,
        object: Term,
        return_flags: &mut u32,
    ) -> Result<Option<Term>, EtsError> {
        let mut runner = self.runner(Some(c_p.process()));
        let result = runner.run_with_context_sized(c_p, object, None, &[]);
        *return_flags = runner.return_flags;
        result
    }

    /// Run a trace program on the argument array `args`, its result built on `c_p`
    /// (`ERTS_PAM_COPY_RESULT`). `in_flags` are the extra `ERTS_PAM_*` flags.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_run_trace), OTP-29.1.1.
    pub fn run_trace(
        &self,
        c_p: &mut crate::CP<'_>,
        args: &[Term],
        in_flags: u32,
        return_flags: &mut u32,
    ) -> Term {
        let mut runner = self.runner(Some(c_p.process()));
        let result = runner.run_trace_sized(c_p, args, in_flags);
        *return_flags = runner.return_flags;
        debug_assert!(result.is_some() || *return_flags == 0);
        result.unwrap_or_else(|| truth(false))
    }

    /// Run a trace program whose result `consume` sees before the pseudo process is cleaned up
    /// (`ERTS_PAM_TMP_RESULT`). `c_p` is `NULL` for a receive event; `self_` is the process
    /// `{self}` names.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_run_trace), OTP-29.1.1.
    pub fn run_trace_temporary<R>(
        &self,
        c_p: Option<&mut crate::CP<'_>>,
        self_: Term,
        args: &[Term],
        consume: impl FnOnce(Term) -> R,
    ) -> R {
        let mut runner = self.runner(c_p.as_deref().map(|c_p| c_p.process()));
        let (outcome, mpsp) = runner.run_program(
            c_p,
            self_,
            (Term::NIL, None),
            args,
            pam::ERTS_PAM_TMP_RESULT,
        );
        let result = consume(outcome.unwrap_or_else(|| truth(false)));
        mpsp.cleanup_keep_heap();
        result
    }

    /// How the clause heads bound the key of an ordered table.
    // Port of erts/emulator/beam/erl_db_tree.c, analyze_pattern and key_boundness, OTP-29.1.1.
    pub(in crate::db) fn tree_keys(&self, keypos: usize) -> TreeKeys {
        const UNBOUND: u8 = 0;
        const PARTIAL: u8 = 1;
        const BOUND: u8 = 2;
        const IMPOSSIBLE: u8 = 3;
        let mut boundness = IMPOSSIBLE;
        let mut least: Option<Term> = None;
        let mut most: Option<Term> = None;
        for clause in &self.data().clauses {
            let head = clause.head;
            let (kind, key) = if is_match_variable(head) {
                (UNBOUND, None)
            } else {
                match keypos
                    .checked_sub(1)
                    .and_then(|index| tuple_view(head)?.get(index))
                {
                    None => (IMPOSSIBLE, None),
                    Some(key) if is_fully_bound(key) => (BOUND, Some(key)),
                    Some(key) if !is_match_variable(key) && !has_map(key) => (PARTIAL, Some(key)),
                    Some(_) => (UNBOUND, None),
                }
            };
            if let Some(key) = key {
                if least.is_none_or(|l| partly_bound_can_match_lesser(key, l)) {
                    least = Some(key);
                }
                if most.is_none_or(|m| partly_bound_can_match_greater(key, m)) {
                    most = Some(key);
                }
            }
            boundness = boundness.min(kind);
        }
        match (boundness, least, most) {
            (IMPOSSIBLE, ..) => TreeKeys::Impossible,
            (BOUND, Some(least), Some(most)) if cmp(least, most) == 0 => TreeKeys::Bound(least),
            (BOUND | PARTIAL, Some(least), Some(most)) => TreeKeys::Partial { least, most },
            _ => TreeKeys::Unbound,
        }
    }

    /// How each clause head names the key, as `analyze_pattern` classifies it for a hash table.
    // Port of erts/emulator/beam/erl_db_hash.c, analyze_pattern, OTP-29.1.1.
    pub(in crate::db) fn head_keys(&self, keypos: usize) -> impl Iterator<Item = HeadKey> + '_ {
        self.data().clauses.iter().map(move |clause| {
            let head = clause.head;
            if is_match_variable(head) {
                return HeadKey::Variable;
            }
            let key = keypos
                .checked_sub(1)
                .and_then(|index| tuple_view(head)?.get(index));
            match key {
                None => HeadKey::Missing,
                Some(key) if is_fully_bound(key) => HeadKey::Bound(key),
                Some(_) => HeadKey::Unbound,
            }
        })
    }

    /// Whether every compiled clause reconstructs the matched object with the same key.
    pub(in crate::db) fn keeps_key(&self, keypos: usize) -> bool {
        self.data()
            .clauses
            .iter()
            .all(|clause| db_match_keeps_key(keypos, clause.head, &clause.body))
    }
}

/// Whether the single body term of a clause returns a tuple with the key `match` has.
// Port of erts/emulator/beam/erl_db_util.c:1422 (db_match_keeps_key), OTP-29.1.1.
fn db_match_keeps_key(keypos: usize, r#match: Term, body: &[Term]) -> bool {
    let [single_body_term] = *body else {
        return false;
    };
    if single_body_term == Term::atom(atoms::DOLLARUNDERSCORE) {
        // Same tuple is returned.
        return true;
    }
    let Some(single_body_term_tpl) = tuple_view(single_body_term) else {
        return false;
    };
    let Ok(match_key) = key_at(r#match, keypos) else {
        // Can't get key out of match.
        return false;
    };
    let (single_body_subterm, const_mode) = if single_body_term_tpl.len() == 2
        && single_body_term_tpl.get(0) == Some(Term::atom(atoms::CONST))
    {
        // {const, {"ets-tuple constant"}}
        (single_body_term_tpl.get(1).expect("arity 2"), true)
    } else if single_body_term_tpl.len() == 1 {
        // {{"ets-tuple construction"}}
        (single_body_term_tpl.get(0).expect("arity 1"), false)
    } else {
        // Not a tuple construction.
        return false;
    };
    let Ok(single_body_subterm_key) = key_at(single_body_subterm, keypos) else {
        // Can't get key out of single body subterm.
        return false;
    };
    if db_match_eq_body(match_key, single_body_subterm_key, const_mode) {
        // Tuple with same key is returned.
        return true;
    }
    if const_mode {
        // Constant key did not match.
        return false;
    }
    let Some(tpl) = tuple_view(single_body_subterm_key) else {
        // Can't possibly be an element instruction.
        return false;
    };
    tpl.len() == 3
        && tpl.get(0) == Some(Term::atom(atoms::ELEMENT))
        && tpl.get(2) == Some(Term::atom(atoms::DOLLARUNDERSCORE))
        && tpl.get(1).and_then(Term::as_small) == i64::try_from(keypos).ok()
}

impl MatchRunner<'_> {
    /// Run the match program; the result is built on `c_p`.
    // Port of erts/emulator/beam/erl_db_util.c (db_match_dbterm_uncompressed,
    // ERTS_PAM_COPY_RESULT), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn run_with_context_sized(
        &mut self,
        c_p: &mut crate::CP<'_>,
        object: Term,
        stored: Option<&StoredTerm>,
        args: &[Term],
    ) -> Result<Option<Term>, EtsError> {
        let self_ = crate::native_hooks::from_raw(
            c_p.heap()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let (result, mpsp) = self.run_program(
            Some(c_p),
            self_,
            (object, stored),
            args,
            pam::ERTS_PAM_COPY_RESULT,
        );
        mpsp.cleanup_keep_heap();
        Ok(result)
    }

    /// Run a trace program on `args`, the result built on `c_p`.
    #[inline(always)]
    fn run_trace_sized(
        &mut self,
        c_p: &mut crate::CP<'_>,
        args: &[Term],
        in_flags: u32,
    ) -> Option<Term> {
        let self_ = crate::native_hooks::from_raw(
            c_p.heap()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let (result, mpsp) = self.run_program(
            Some(c_p),
            self_,
            (Term::NIL, None),
            args,
            pam::ERTS_PAM_COPY_RESULT | in_flags,
        );
        mpsp.cleanup_keep_heap();
        result
    }

    /// Consume the result before resetting the match pseudo-process heap.
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match, ERTS_PAM_TMP_RESULT), OTP-29.1.1.
    pub(in crate::db) fn run_temporary<R>(
        &mut self,
        (c_p, self_): (Option<&mut crate::CP<'_>>, Term),
        (object, args): (Term, &[Term]),
        consume: impl FnOnce(Option<Term>) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        let (outcome, mpsp) =
            self.run_program(c_p, self_, (object, None), args, pam::ERTS_PAM_TMP_RESULT);
        let result = consume(outcome);
        mpsp.cleanup_keep_heap();
        result
    }

    #[inline(always)]
    fn run_program(
        &mut self,
        c_p: Option<&mut crate::CP<'_>>,
        self_: Term,
        (object, stored): (Term, Option<&StoredTerm>),
        args: &[Term],
        in_flags: u32,
    ) -> (Option<Term>, &mut raw::ErtsMatchPseudoProcess) {
        let mpsp = self.mpsp.get_mut();
        let outcome = pam::db_prog_match(
            c_p,
            self_,
            self.text,
            mpsp,
            (
                self.program.num_bindings as usize,
                self.program.trace_session,
            ),
            (object, stored),
            args,
            in_flags,
        );
        self.return_flags = 0;
        let result = outcome.map(|outcome| {
            self.return_flags = outcome.return_flags;
            outcome.value
        });
        (result, mpsp)
    }
}

fn key_at(term: Term, keypos: usize) -> Result<Term, EtsError> {
    tuple(term)?
        .get(keypos.checked_sub(1).ok_or(EtsError::BadArg)?)
        .copied()
        .ok_or(EtsError::BadArg)
}

/// Whether `b` is guaranteed to always construct the same term as `a` has matched.
// Port of erts/emulator/beam/erl_db_util.c:1333 (db_match_eq_body), OTP-29.1.1.
fn db_match_eq_body(mut a: Term, mut b: Term, mut const_mode: bool) -> bool {
    const CONST_MODE_OFF: Term = Term::NON_VALUE;
    const CONST: Term = Term::atom(atoms::CONST);
    const UNDERSCORE: Term = Term::atom(atoms::UNDERSCORE);
    const DOLLAR_DOLLAR: Term = Term::atom(atoms::DOLLARDOLLAR);
    const DOLLAR_UNDERSCORE: Term = Term::atom(atoms::DOLLARUNDERSCORE);

    let mut stack = EStack::<16>::new();

    loop {
        if let Some((b_head, b_tail)) = cons(b) {
            let Some((a_head, a_tail)) = cons(a) else {
                return false;
            };
            stack.push(a_tail);
            stack.push(b_tail);
            a = a_head;
            b = b_head;
            continue;
        } else if !b.is_immed() {
            if let Some(mut bp) = tuple_view(b) {
                if !const_mode {
                    if bp.len() == 1
                        && let Some(inner) = bp.get(0)
                        && let Some(inner_view) = tuple_view(inner)
                    {
                        bp = inner_view;
                    } else if bp.len() == 2 && bp.get(0) == Some(CONST) {
                        stack.push(CONST_MODE_OFF);
                        const_mode = true;
                        b = bp.get(1).expect("2-tuple has element 1");
                        continue;
                    } else {
                        return false;
                    }
                }
                let Some(ap) = tuple_view(a) else {
                    return false;
                };
                if ap.len() != bp.len() {
                    return false;
                }
                if !ap.is_empty() {
                    a = ap.get(0).expect("non-empty tuple has element 0");
                    b = bp.get(0).expect("non-empty tuple has element 0");
                    for idx in 1..ap.len() {
                        stack.push(ap.get(idx).expect("tuple element"));
                        stack.push(bp.get(idx).expect("tuple element"));
                    }
                    continue;
                }
            } else if b.is_map() {
                // We don't know what other pairs the matched map may contain.
                return false;
            } else if !exact_eq(a, b) {
                return false;
            }
        } else if a != b
            || a == UNDERSCORE
            || a == DOLLAR_DOLLAR
            || a == DOLLAR_UNDERSCORE
            || (const_mode && variable(a).is_some())
        {
            return false;
        }

        loop {
            let Some(next_b) = stack.pop() else {
                return true;
            };
            if next_b == CONST_MODE_OFF {
                debug_assert!(const_mode);
                const_mode = false;
                continue;
            }
            b = next_b;
            a = stack.pop().expect("ESTACK pair");
            break;
        }
    }
}

/// `am_true` and `am_false`: atoms are compile-time constants in erts.
fn bool_atoms() -> (Atom, Atom) {
    (arinsal_term::atoms::TRUE, arinsal_term::atoms::FALSE)
}

fn bool_term(value: bool) -> Term {
    truth(value)
}

fn truth(value: bool) -> Term {
    let (true_atom, false_atom) = bool_atoms();
    Term::atom(if value { true_atom } else { false_atom })
}

fn integer(value: Term) -> Option<Term> {
    (value.as_small().is_some() || value.bignum_digit_count().is_some()).then_some(value)
}

fn float(value: Term) -> Option<f64> {
    value
        .float_value()
        .or_else(|| integer(value).and_then(big::to_double))
}

/// Whether `term` is a boxed float.
fn is_float_term(term: Term) -> bool {
    term.classify() == TermKind::Number && term.header().is_some_and(|h| h & 63 == 24)
}

/// The IEEE bits of a float term, as `matchEqFloat` compares them.
fn float_bits(term: Term) -> Result<u64, EtsError> {
    float(term).map(f64::to_bits).ok_or(EtsError::BadArg)
}
