//! Match specification compilation and execution, independent of ETS storage.
//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use crate::db::EtsError;
use crate::erl_process::ProcPtr;
use arinsal_arith::big;
use arinsal_term::raw::heap_frag::MbufList;
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{
    Atom, EStack, HeapAlloc, MagicBin, ProcessHeap, ProcessHeapHandle, Term, TermBuilder, TermKind,
    atoms, cmp, exact_eq, global_atoms,
};
use arinsal_thr_progress::InitOnceStatic;
mod dmc;
mod pam;
pub(in crate::db) use pam::ERTS_PAM_COPY_RESULT;
pub(crate) use pam::{ERTS_PAM_TMP_RESULT, MATCH_SET_EXCEPTION_TRACE, MATCH_SET_RETURN_TRACE};
pub(crate) use raw::ErtsMatchPseudoProcess;
mod raw;

/// An immutable match program reusable by ETS and tracing: a reference to its magic binary
/// (`Binary *`), so a clone is `MatchSetRef`.
#[derive(Clone)]
pub struct MatchProgram(MagicBin);

// Port of erts/emulator/beam/erl_db_util.h (MatchProg), OTP-29.1.1.
// The DMC words follow this header in the same magic binary.
#[repr(C)]
/// A compiled ETS or trace match program owned by its magic binary.
pub(crate) struct MatchProg {
    term_save: MbufList,
    num_bindings: i32,
    saved_program_buf: MbufList,
    saved_program: Term,
    heap_size: usize,
    stack_offset: usize,
    /// `prog->trace_session`: the key of the session the trace operations of the program act
    /// in, `0` for a program of no session.
    trace_session: u64,
}

const _: () = assert!(std::mem::size_of::<MatchProg>() == 56);

// Port of erts/emulator/beam/erl_db_util.c (erts_db_match_prog_destructor), OTP-29.1.1.
arinsal_term::magic_payload!(MatchProg => erts_db_match_prog_destructor);

/// Visit the off-heap chain of the program's constants (`term_save`), then the chain of the
/// saved match specification (`saved_program_buf`).
// Port of erts/emulator/beam/erl_db_util.c:2133 (erts_match_prog_foreach_offheap), OTP-29.1.1.
pub(crate) fn erts_match_prog_foreach_offheap(prog: &MatchProg, mut func: impl FnMut(usize)) {
    for fragment in prog.term_save.iter().chain(prog.saved_program_buf.iter()) {
        func(fragment.off_heap_first());
    }
}

/// Release the pseudo process's last result and its run heap.
// Port of erts/emulator/beam/erl_db_util.c:553 (erts_match_set_release_result), OTP-29.1.1.
pub(crate) fn erts_match_set_release_result(c_p: Option<&crate::Process>) {
    raw::get_match_pseudo_process(c_p, 0);
}

/// Release a trace result whose storage is still owned by the match pseudo process.
// Port of erts/emulator/beam/global.h:1622 (erts_match_set_release_result_trace), OTP-29.1.1.
pub(crate) fn erts_match_set_release_result_trace(c_p: &crate::Process, result: Term) {
    if !result.is_immed() {
        erts_match_set_release_result(Some(c_p));
    }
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
    let program =
        match MatchProgram::compile_with_flags(specification, cflags, Some(c_p.heap_mut())) {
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
                pam::ERTS_PAM_COPY_RESULT | pam::ERTS_PAM_IGNORE_TRACE_SILENT,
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
            let Some(triple) = Tuple::try_from(clause)
                .ok()
                .filter(|tuple| tuple.arity() == 3)
            else {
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

        drop(dmc::db_match_compile(
            matches,
            guards,
            bodies,
            cflags,
            Some(prefix_flags),
            Some(&mut err_info),
        ));
    }
    err_info.format(dst)
}

/// `term == am_Underscore || db_is_variable(term) >= 0`.
// Port of erts/emulator/beam/erl_db_tree.c (do_cmp_partly_bound, key_given), OTP-29.1.1.
pub(super) fn is_match_variable(term: Term) -> bool {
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
            let (Ok(at), Ok(bt)) = (Tuple::try_from(a), Tuple::try_from(b)) else {
                return cmp(a, b);
            };
            if at.arity() != bt.arity() {
                return if at.arity() < bt.arity() { -1 } else { 1 };
            }
            for (x, y) in at.elements().zip(bt.elements()) {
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
            let (Ok(at), Ok(bt)) = (Tuple::try_from(a), Tuple::try_from(b)) else {
                return false;
            };
            if at.arity() != bt.arity() {
                return (at.arity() < bt.arity()) == lesser;
            }
            for (x, y) in at.elements().zip(bt.elements()) {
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
pub(super) fn partly_bound_can_match_lesser(a: Term, b: Term) -> bool {
    do_partly_bound_can_match(a, b, true, &mut false)
}

/// Whether `a` (a key pattern) can match a key greater than `b`'s.
pub(super) fn partly_bound_can_match_greater(a: Term, b: Term) -> bool {
    do_partly_bound_can_match(a, b, false, &mut false)
}

/// Port of erts/emulator/beam/erl_db_util.c (db_is_fully_bound), OTP-29.1.1.
/// Maps count as variable, like in erts.
pub(super) fn is_fully_bound(term: Term) -> bool {
    let mut stack = EStack::<16>::new();
    stack.push(term);
    while let Some(mut node) = stack.pop() {
        match node.tagged_word() & 3 {
            1 => {
                while let Some((head, tail)) = cons(node) {
                    stack.push(head);
                    node = tail;
                }
                stack.push(node);
            }
            2 => {
                if let Ok(tuple) = Tuple::try_from(node) {
                    stack.extend(tuple.elements());
                } else if node.is_map() {
                    return false;
                }
            }
            3 if is_match_variable(node) => return false,
            _ => {}
        }
    }
    true
}

/// Port of erts/emulator/beam/erl_db_util.c (db_has_map), OTP-29.1.1.
pub(super) fn has_map(term: Term) -> bool {
    let mut stack = EStack::<16>::new();
    stack.push(term);
    while let Some(mut node) = stack.pop() {
        if node.is_list() {
            while let Some((head, tail)) = cons(node) {
                stack.push(head);
                node = tail;
            }
            stack.push(node);
        } else if let Ok(tuple) = Tuple::try_from(node) {
            stack.extend(tuple.elements());
        } else if node.is_map() {
            return true;
        }
    }
    false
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

/// Head and tail of a list cell held by a live source or program heap.
pub(super) fn cons(term: Term) -> Option<(Term, Term)> {
    Cons::try_from(term).ok().map(Cons::pair)
}

/// Count the clauses of a proper match specification before allocating the compiler arrays.
pub(super) fn match_spec_clause_count(mut pattern: Term) -> Result<usize, EtsError> {
    let mut count = 0;
    while let Some((_, tail)) = cons(pattern) {
        count += 1;
        pattern = tail;
    }
    if pattern == Term::NIL {
        Ok(count)
    } else {
        Err(EtsError::BadArg)
    }
}

/// The head, guard and body of a clause validated by `analyze_pattern`.
pub(super) fn match_spec_clause(term: Term) -> Result<[Term; 3], EtsError> {
    let clause = Tuple::try_from(term).map_err(|_| EtsError::BadArg)?;
    if clause.arity() != 3 {
        return Err(EtsError::BadArg);
    }
    Ok([
        clause.get(0).unwrap(),
        clause.get(1).unwrap(),
        clause.get(2).unwrap(),
    ])
}

pub(super) use raw::match_spec_term_array;

fn variable(term: Term) -> Option<usize> {
    // Port of erts/emulator/beam/erl_db_util.c:3896 (db_is_variable), OTP-29.1.1.
    let text = global_atoms().text(term.as_atom()?);
    let digits = text.strip_prefix('$')?;
    let (&first, rest) = digits.as_bytes().split_first()?;
    if first == b'0' && !rest.is_empty() {
        return None;
    }
    let mut number = 0i32;
    for digit in digits.bytes() {
        if !digit.is_ascii_digit() {
            return None;
        }
        number = number
            .wrapping_mul(10)
            .wrapping_add(i32::from(digit - b'0'));
    }
    usize::try_from(number).ok()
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

    /// Compile a match specification term, rejecting invalid or unsupported syntax.
    pub fn compile(specification: Term) -> Result<Self, EtsError> {
        Self::compile_with_flags(specification, dmc::DCOMP_TABLE, None)
    }

    /// The match specification a tracing program was compiled from, in the program's own
    /// heap fragment: valid while the program is referenced.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_get_source), OTP-29.1.1.
    pub fn source(&self) -> Term {
        self.data().saved_program
    }

    /// Compile a trace pattern of `MFA` (`send`, `receive`, or a function): the program,
    /// then `copy_struct(matchexpr)` into `saved_program_buf`. `session` is
    /// `prog->trace_session`.
    // Port of erts/emulator/beam/erl_db_util.c:1178 (erts_match_set_compile_trace),
    // OTP-29.1.1.
    pub fn erts_match_set_compile_trace(
        p: &mut ProcessHeap,
        matchexpr: Term,
        session: u64,
        mfa: Term,
    ) -> Result<Self, EtsError> {
        let flags = match mfa.as_atom() {
            Some(atoms::RECEIVE) => dmc::DCOMP_TRACE,
            Some(atoms::SEND) => dmc::DCOMP_TRACE | dmc::DCOMP_ALLOW_TRACE_OPS,
            _ => dmc::DCOMP_TRACE | dmc::DCOMP_CALL_TRACE | dmc::DCOMP_ALLOW_TRACE_OPS,
        };
        let mut program = Self::compile_with_flags(matchexpr, flags, Some(p))?;
        raw::save_trace_source(&mut program, matchexpr, session);
        Ok(program)
    }

    // Port of erts/emulator/beam/erl_db_util.c (db_match_set_compile), OTP-29.1.1.
    fn compile_with_flags(
        specification: Term,
        cflags: u32,
        mut p: Option<&mut ProcessHeap>,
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
            let triple = Tuple::try_from(clause)
                .ok()
                .filter(|tuple| tuple.arity() == 3)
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
                let mut heap = ProcessHeapHandle(p.as_deref_mut().expect("process for trace head"));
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

        let compiled =
            dmc::db_match_compile(matches, guards, bodies, cflags, Some(prefix_flags), None)?;
        Ok(Self::from_compiled(compiled))
    }

    // Port of erts/emulator/beam/erl_db_util.c:2070 (db_match_compile), OTP-29.1.1.
    fn from_compiled(compiled: dmc::Compiled) -> Self {
        let stack_offset = compiled.num_bindings * std::mem::size_of::<Term>();
        let heap_size = stack_offset + compiled.stack_need * std::mem::size_of::<Term>();
        let payload = MatchProg {
            term_save: compiled.term_save,
            num_bindings: i32::try_from(compiled.num_bindings).expect("DMC variable count fits"),
            saved_program_buf: MbufList::EMPTY,
            saved_program: Term::NIL,
            heap_size,
            stack_offset,
            trace_session: 0,
        };
        Self(raw::make_match_program(payload, compiled.text.as_slice()))
    }

    /// Compile the arrays collected by the table's `analyze_pattern`.
    pub(in crate::db) fn db_match_compile(
        matches: &mut [Term],
        guards: &mut [Term],
        bodies: &mut [Term],
    ) -> Result<Self, EtsError> {
        let compiled =
            dmc::db_match_compile(matches, guards, bodies, dmc::DCOMP_TABLE, None, None)?;
        Ok(Self::from_compiled(compiled))
    }

    /// Opaque reference for the compiled program in a continuation term.
    // Port of erts/emulator/beam/erl_db_util.h (erts_db_make_match_prog_ref), OTP-29.1.1.
    pub fn reference<H: HeapAlloc>(&self, dst: &mut H) -> Term {
        TermBuilder::new(dst).magic_ref(self.0.clone())
    }

    /// Write the program reference at the start of the caller's reserved block.
    // Port of erts/emulator/beam/erl_db_util.h:617 (erts_db_make_match_prog_ref), OTP-29.1.1.
    pub(in crate::db) fn reference_at<H: HeapAlloc>(&self, dst: &mut H, hp: &mut *mut u64) -> Term {
        let end = hp.wrapping_add(arinsal_term::raw::ERTS_REF_THING_SIZE);
        let mut block = arinsal_term::HeapReservation::static_init(dst, *hp, end);
        let reference = self.reference(&mut block);
        *hp = block.close_static();
        reference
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
        let self_ = c_p.proc_ptr();
        let result = self.db_prog_match(
            Some(self_),
            self_,
            object,
            &[],
            pam::ERTS_PAM_COPY_RESULT,
            return_flags,
        );
        Ok((!result.is_non_value()).then_some(result))
    }

    /// Run a trace program on `args`, placing its result according to `in_flags`.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_run_trace), OTP-29.1.1.
    pub fn run_trace(
        &self,
        c_p: &mut crate::CP<'_>,
        args: &[Term],
        in_flags: u32,
        return_flags: &mut u32,
    ) -> Term {
        let self_ = c_p.proc_ptr();
        let result =
            self.db_prog_match(Some(self_), self_, Term::NIL, args, in_flags, return_flags);
        if result.is_non_value() || result.is_immed() {
            erts_match_set_release_result(Some(c_p.process()));
        }
        if result.is_non_value() {
            truth(false)
        } else {
            result
        }
    }

    /// Run a trace program whose result `consume` sees before the pseudo process is cleaned up
    /// (`ERTS_PAM_TMP_RESULT`). `c_p` is `NULL` for a receive event; `self_` is the process
    /// `{self}` names.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_run_trace), OTP-29.1.1.
    pub(crate) fn run_trace_temporary<R>(
        &self,
        mut c_p: Option<&mut crate::CP<'_>>,
        self_: ProcPtr,
        args: &[Term],
        consume: impl FnOnce(Term) -> R,
    ) -> R {
        let outcome = self.db_prog_match(
            c_p.as_deref_mut().map(|process| process.proc_ptr()),
            self_,
            Term::NIL,
            args,
            pam::ERTS_PAM_TMP_RESULT,
            &mut 0,
        );
        let result = consume(if outcome.is_non_value() {
            truth(false)
        } else {
            outcome
        });
        erts_match_set_release_result(c_p.as_deref().map(|c_p| c_p.process()));
        result
    }
}

/// Whether the single body term of a clause returns a tuple with the key `match` has.
// Port of erts/emulator/beam/erl_db_util.c:1422 (db_match_keeps_key), OTP-29.1.1.
pub(super) fn db_match_keeps_key(keypos: usize, r#match: Term, body: Term) -> bool {
    let Some((single_body_term, Term::NIL)) = cons(body) else {
        return false;
    };
    if single_body_term == Term::atom(atoms::DOLLARUNDERSCORE) {
        // Same tuple is returned.
        return true;
    }
    let Ok(single_body_term_tpl) = Tuple::try_from(single_body_term) else {
        return false;
    };
    let Ok(match_key) = super::key_of(r#match, keypos) else {
        // Can't get key out of match.
        return false;
    };
    let (single_body_subterm, const_mode) = if single_body_term_tpl.arity() == 2
        && single_body_term_tpl.get(0) == Some(Term::atom(atoms::CONST))
    {
        // {const, {"ets-tuple constant"}}
        (single_body_term_tpl.get(1).expect("arity 2"), true)
    } else if single_body_term_tpl.arity() == 1 {
        // {{"ets-tuple construction"}}
        (single_body_term_tpl.get(0).expect("arity 1"), false)
    } else {
        // Not a tuple construction.
        return false;
    };
    let Ok(single_body_subterm_key) = super::key_of(single_body_subterm, keypos) else {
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
    let Ok(tpl) = Tuple::try_from(single_body_subterm_key) else {
        // Can't possibly be an element instruction.
        return false;
    };
    tpl.arity() == 3
        && tpl.get(0) == Some(Term::atom(atoms::ELEMENT))
        && tpl.get(2) == Some(Term::atom(atoms::DOLLARUNDERSCORE))
        && tpl.get(1).and_then(Term::as_small) == i64::try_from(keypos).ok()
}

impl MatchProgram {
    /// The program, ready to run on the rows of a table for `c_p`. No other program runs on this
    /// thread until the last of them.
    #[inline(always)]
    pub(in crate::db) fn scan(&self, c_p: ProcPtr) -> TableScan<'_> {
        TableScan(c_p, pam::ProgramRun::new(Some(c_p), self))
    }

    /// Consume the result before resetting the match pseudo-process heap.
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match, ERTS_PAM_TMP_RESULT), OTP-29.1.1.
    pub(in crate::db) fn run_temporary<R>(
        &self,
        (c_p, self_): (Option<&mut crate::CP<'_>>, ProcPtr),
        (object, args): (Term, &[Term]),
        consume: impl FnOnce(Option<Term>) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        let result = self.db_prog_match(
            c_p.map(|process| process.proc_ptr()),
            self_,
            object,
            args,
            pam::ERTS_PAM_TMP_RESULT,
            &mut 0,
        );
        consume((!result.is_non_value()).then_some(result))
    }

    #[inline(always)]
    fn db_prog_match(
        &self,
        c_p: Option<ProcPtr>,
        self_: ProcPtr,
        object: Term,
        args: &[Term],
        in_flags: u32,
        return_flags: &mut u32,
    ) -> Term {
        pam::ProgramRun::new(c_p, self).db_prog_match(self_, object, args, in_flags, return_flags)
    }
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
            if let Ok(mut bp) = Tuple::try_from(b) {
                if !const_mode {
                    if bp.arity() == 1
                        && let Some(inner) = bp.get(0)
                        && let Ok(inner_view) = Tuple::try_from(inner)
                    {
                        bp = inner_view;
                    } else if bp.arity() == 2 && bp.get(0) == Some(CONST) {
                        stack.push(CONST_MODE_OFF);
                        const_mode = true;
                        b = bp.get(1).expect("2-tuple has element 1");
                        continue;
                    } else {
                        return false;
                    }
                }
                let Ok(ap) = Tuple::try_from(a) else {
                    return false;
                };
                if ap.arity() != bp.arity() {
                    return false;
                }
                if ap.arity() != 0 {
                    a = ap.get(0).expect("non-empty tuple has element 0");
                    b = bp.get(0).expect("non-empty tuple has element 0");
                    for idx in 1..ap.arity() {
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

/// A match program that runs on the rows of a table.
pub(in crate::db) struct TableScan<'a>(ProcPtr, pam::ProgramRun<'a>);

impl TableScan<'_> {
    /// Run the program on the contiguous tuple of an uncompressed table object.
    // Port of erts/emulator/beam/erl_db_util.c:6196 (db_match_dbterm_uncompressed), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn db_match_dbterm_uncompressed(&mut self, object: Term, flags: u32) -> Term {
        let flags = flags | pam::ERTS_PAM_CONTIGUOUS_TUPLE;
        self.1.cleanup();
        self.1.db_prog_match(self.0, object, &[], flags, &mut 0)
    }
}
