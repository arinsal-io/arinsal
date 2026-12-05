//! Match specification compilation and execution, independent of ETS storage.
//! Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use crate::db::{EtsError, StoredTerm, arithmetic_error, integer_is_negative};
use arinsal_arith::big;
use arinsal_etf::OwnedTerm;
use arinsal_term::{
    Atom, HeapAlloc, Identity, MAX_SMALL, MIN_SMALL, MagicBin, Term, TermBuilder, TermKind,
    VecHeap, cmp, copy_term, exact_eq, global_atoms, to_owned,
};
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
mod dmc;
mod pam;
pub(crate) use pam::PamState;
mod raw;

// Port of erts/emulator/beam/erl_db_util.c (trace_control_word), OTP-29.1.1.
static TRACE_CONTROL_WORD: AtomicU32 = AtomicU32::new(0);

/// Read the emulator trace control word.
// Port of erts/emulator/beam/erl_db_util.c (db_get_trace_control_word), OTP-29.1.1.
pub fn trace_control_word() -> Term {
    Term::small(i64::from(TRACE_CONTROL_WORD.load(AtomicOrdering::Acquire))).unwrap()
}

/// Set the emulator trace control word and return its previous value.
// Port of erts/emulator/beam/erl_db_util.c (db_set_trace_control_word), OTP-29.1.1.
pub fn set_trace_control_word(new: Term) -> Result<Term, EtsError> {
    let value =
        u32::try_from(new.as_small().ok_or(EtsError::BadArg)?).map_err(|_| EtsError::BadArg)?;
    let old = TRACE_CONTROL_WORD.swap(value, AtomicOrdering::Release);
    Ok(Term::small(i64::from(old)).unwrap())
}

// Port of erts/emulator/beam/erl_db_util.c (db_set_trace_control_word_fake_1), OTP-29.1.1.
fn set_trace_control_word_fake(new: Term) -> Result<Term, EtsError> {
    u32::try_from(new.as_small().ok_or(EtsError::BadArg)?).map_err(|_| EtsError::BadArg)?;
    Ok(trace_control_word())
}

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

/// An immutable match program reusable by ETS and tracing.
pub struct MatchProgram(MagicBin);

// Port of erts/emulator/beam/erl_db_util.h (MatchProg), OTP-29.1.1.
// The DMC words follow this header in the same magic binary.
#[repr(C)]
struct MatchProg {
    // Clauses point into this stable, private heap.
    _heap: Box<VecHeap>,
    clauses: Vec<Clause>,
    num_bindings: usize,
    stack_need: usize,
    trace: bool,
}

const _: () = assert!(std::mem::size_of::<MatchProg>() == 56);

// Port of erts/emulator/beam/erl_db_util.c (erts_db_match_prog_destructor), OTP-29.1.1.
arinsal_term::magic_payload!(MatchProg => erts_db_match_prog_destructor);

/// Match pseudo-process state kept for one whole table traversal.
// Port of erts/emulator/beam/erl_db_hash.c (match_traverse reuses the process
// match state for each DbTerm), OTP-29.1.1.
pub(in crate::db) struct MatchRunner<'a> {
    _program: &'a MatchProg,
    text: *const u64,
    state: Option<Box<pam::PamState>>,
}

// Port of erts/emulator/beam/erl_db_util.c (get_match_pseudo_process), OTP-29.1.1.
thread_local! {
    static MATCH_PSEUDO_PROCESS_KEY: Cell<Option<Box<pam::PamState>>> = const { Cell::new(None) };
}

impl Drop for MatchRunner<'_> {
    fn drop(&mut self) {
        let mut state = Some(self.state.take().expect("live match pseudo process"));
        crate::erl_process::erts_get_scheduler_data(|esdp| {
            esdp.match_pseudo_process().set(state.take());
        });
        if let Some(state) = state {
            MATCH_PSEUDO_PROCESS_KEY.set(Some(state));
        }
    }
}

/// Process and tracing values supplied by the VM when a match program runs.
pub trait MatchContext {
    /// Process identifier returned by `self/0`.
    fn self_pid(&self) -> Option<Term> {
        None
    }

    /// Local node name returned by `node/0`.
    fn node_name(&self) -> Option<Term> {
        None
    }

    /// Resolve the node owning a pid, port, or reference.
    fn node_of(&self, term: Term) -> Option<Term> {
        let node = match term.identity()? {
            arinsal_term::Identity::Pid { node, .. }
            | arinsal_term::Identity::Port { node, .. }
            | arinsal_term::Identity::Ref { node, .. } => node,
        };
        Some(Term::atom(node))
    }

    /// Execute a tracing-only match-spec operation.
    fn trace_operation(&self, _name: &str, _arguments: &[Term]) -> Result<Term, EtsError> {
        Err(EtsError::Unsupported("trace match specification context"))
    }

    /// Flags collected by a tracing match-spec test run.
    fn trace_flags(&self) -> Vec<Term> {
        Vec::new()
    }
}

impl MatchContext for () {}

pub(in crate::db) struct EmptyContext;
impl MatchContext for EmptyContext {
    fn node_name(&self) -> Option<Term> {
        Some(Term::atom(global_atoms().intern("nonode@nohost").ok()?))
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
pub fn match_spec_test<H: HeapAlloc, C: MatchContext>(
    against: Term,
    specification: Term,
    dialect: MatchDialect,
    dst: &mut H,
    context: &C,
) -> Result<Term, EtsError> {
    struct TestContext<'a, C> {
        inner: &'a C,
        flags: Cell<u8>,
    }
    impl<C: MatchContext> MatchContext for TestContext<'_, C> {
        fn self_pid(&self) -> Option<Term> {
            self.inner.self_pid()
        }
        fn node_name(&self) -> Option<Term> {
            self.inner.node_name()
        }
        fn node_of(&self, term: Term) -> Option<Term> {
            self.inner.node_of(term)
        }
        fn trace_operation(&self, name: &str, arguments: &[Term]) -> Result<Term, EtsError> {
            match name {
                "message" => Ok(arguments[0]),
                "set_seq_token" => Ok(truth(true)),
                "caller" | "caller_line" => {
                    Ok(Term::atom(global_atoms().intern("undefined").unwrap()))
                }
                "return_trace" => {
                    self.flags.set(self.flags.get() | 1);
                    Ok(truth(true))
                }
                "exception_trace" => {
                    self.flags.set(self.flags.get() | 2);
                    Ok(truth(true))
                }
                _ => self
                    .inner
                    .trace_operation(name, arguments)
                    .or_else(|_| Ok(truth(true))),
            }
        }
        fn trace_flags(&self) -> Vec<Term> {
            let mut flags = self.inner.trace_flags();
            if self.flags.get() & 1 != 0 {
                flags.push(Term::atom(global_atoms().intern("return_trace").unwrap()));
            }
            if self.flags.get() & 2 != 0 {
                flags.push(Term::atom(
                    global_atoms().intern("exception_trace").unwrap(),
                ));
            }
            flags
        }
    }
    if dialect == MatchDialect::Trace
        && !matches!(against.classify(), TermKind::List | TermKind::Nil)
    {
        return Err(EtsError::BadArg);
    }
    let cflags = test_cflags(dialect == MatchDialect::Trace);
    let lint_res = db_match_set_lint(specification, cflags, dst)?;
    let program = match MatchProgram::compile_with_flags(specification, cflags) {
        Ok(program) => program,
        Err(_) => {
            return Ok(TermBuilder::new(dst).tuple(&[
                Term::atom(global_atoms().intern("error").unwrap()),
                lint_res,
            ])?);
        }
    };
    let test_context = TestContext {
        inner: context,
        flags: Cell::new(0),
    };
    let result = program
        .run_with_context(against, dst, &test_context)?
        .unwrap_or_else(|| truth(false));
    let flags = test_context
        .trace_flags()
        .into_iter()
        .map(|flag| copy_term(flag, dst))
        .collect::<Result<Vec<_>, _>>()?;
    let flags = TermBuilder::new(dst).list_from_iter(flags)?;
    Ok(TermBuilder::new(dst).tuple(&[
        Term::atom(global_atoms().intern("ok").unwrap()),
        result,
        flags,
        lint_res,
    ])?)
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
                TermBuilder::new(dst).tuple_from_fn(len, |_, _| {
                    let (arg, tail) = cons(args).unwrap();
                    args = tail;
                    arg
                })?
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

/// Whether a term is `'_'` or a `'$N'` match variable.
fn is_match_variable(term: Term) -> bool {
    let Some(atom) = term.as_atom() else {
        return false;
    };
    global_atoms().text(atom).is_some_and(|text| {
        text == "_"
            || text
                .strip_prefix('$')
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn sign(order: Ordering) -> i32 {
    order as i32
}

/// Port of erts/emulator/beam/erl_db_tree.c (do_cmp_partly_bound), OTP-29.1.1.
fn do_cmp_partly_bound(a: Term, b: Term, done: &mut bool) -> i32 {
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
                    return sign(cmp(a, b));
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
                return sign(cmp(a, b));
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
        _ => sign(cmp(a, b)),
    }
}

/// Port of erts/emulator/beam/erl_db_tree.c (cmp_partly_bound), OTP-29.1.1.
pub(in crate::db) fn cmp_partly_bound(partly_bound_key: Term, bound_key: Term) -> i32 {
    do_cmp_partly_bound(partly_bound_key, bound_key, &mut false)
}

/// Shared walk of `do_partly_bound_can_match_lesser/greater`; `lesser` picks the direction.
// Port of erts/emulator/beam/erl_db_tree.c and :4059, OTP-29.1.1.
fn do_partly_bound_can_match(a: Term, b: Term, lesser: bool, done: &mut bool) -> bool {
    let want = |order: i32| if lesser { order < 0 } else { order > 0 };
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
            let order = sign(cmp(a, b));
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

fn atom_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|name| name.to_string())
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
    // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (db_is_variable).
    let text = global_atoms().text(term.as_atom()?)?;
    let digits = text.strip_prefix('$')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<usize>().ok()
}

/// Stack kept free below the match-spec compiler's deepest frame.
// Port of erts/emulator/beam/erl_db_util.c (ERTS_DB_STACK_MARGIN), OTP-29.1.1.
const ERTS_DB_STACK_MARGIN: usize = std::mem::size_of::<usize>() * 1024;

/// Whether the native stack of the current thread is within `ERTS_DB_STACK_MARGIN` of
/// `limit` (`erts_get_stacklimit()`), at which point the compiler gives up with
/// `system_limit`.
// Port of erts/emulator/beam/erl_db_util.c (stack_guard_downwards, stack_guard_upwards and
// the choice between them in db_initialize_util), OTP-29.1.1.
#[inline(never)]
pub(in crate::db) fn stack_guard(limit: usize) -> bool {
    use arinsal_alloc::ethr;
    static DOWNWARDS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let downwards =
        *DOWNWARDS.get_or_init(|| ethr::erts_check_if_stack_grows_downwards(ethr::stack_marker()));
    let c = ethr::stack_marker();
    if downwards {
        ethr::erts_check_below_limit(c, limit.wrapping_add(ERTS_DB_STACK_MARGIN))
    } else {
        ethr::erts_check_above_limit(c, limit.wrapping_sub(ERTS_DB_STACK_MARGIN))
    }
}

impl MatchProgram {
    #[inline]
    fn data(&self) -> &MatchProg {
        self.0
            .downcast_ref::<MatchProg>()
            .expect("match program binary")
    }

    // Port of erts/emulator/beam/erl_db_util.c (get_match_pseudo_process), OTP-29.1.1.
    pub(in crate::db) fn runner(&self) -> MatchRunner<'_> {
        let program = self.data();
        let mut state =
            crate::erl_process::erts_get_scheduler_data(|esdp| esdp.match_pseudo_process().take())
                .flatten()
                .or_else(|| MATCH_PSEUDO_PROCESS_KEY.take())
                .unwrap_or_else(|| {
                    Box::new(pam::PamState::new(program.stack_need, program.num_bindings))
                });
        state.prepare(program.stack_need, program.num_bindings);
        let text = self
            .0
            .trailing_ptr::<MatchProg>(8)
            .expect("match program words")
            .cast::<u64>();
        MatchRunner {
            _program: program,
            text,
            state: Some(state),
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

    /// Compile an ETS `match` or `match_object` head without guards.
    pub fn from_pattern(pattern: Term, whole_object: bool) -> Result<Self, EtsError> {
        let mut heap = VecHeap::new();
        let marker = Term::atom(
            global_atoms()
                .intern(if whole_object { "$_" } else { "$$" })
                .map_err(|_| EtsError::BadArg)?,
        );
        // One heap for pattern and specification: the program keeps the pattern terms.
        let pattern = copy_term(pattern, &mut heap)?;
        let mut builder = TermBuilder::new(&mut heap);
        let body = builder.list_from_iter([marker])?;
        let clause = builder.tuple(&[pattern, Term::NIL, body])?;
        let spec = builder.list_from_iter([clause])?;
        Self::compile_in(heap, spec, dmc::DCOMP_TABLE)
    }

    /// Compile a match specification term, rejecting invalid or unsupported syntax.
    pub fn compile(specification: Term) -> Result<Self, EtsError> {
        Self::compile_with_flags(specification, dmc::DCOMP_TABLE)
    }

    /// Compile a tracing match specification, including effectful trace forms.
    pub fn compile_trace(specification: Term) -> Result<Self, EtsError> {
        Self::compile_with_flags(
            specification,
            dmc::DCOMP_TRACE | dmc::DCOMP_CALL_TRACE | dmc::DCOMP_ALLOW_TRACE_OPS,
        )
    }

    /// Compile a `send` or `receive` event match specification.
    ///
    /// `send` patterns drop the call-only forms; `receive` patterns also drop the
    /// effectful trace forms.
    // Port of erts/emulator/beam/erl_db_util.c (erts_match_set_compile_trace flags),
    // OTP-29.1.1; `check_trace` in the compiler enforces them.
    pub fn compile_trace_event(specification: Term, receive: bool) -> Result<Self, EtsError> {
        Self::compile_with_flags(
            specification,
            if receive {
                dmc::DCOMP_TRACE
            } else {
                dmc::DCOMP_TRACE | dmc::DCOMP_ALLOW_TRACE_OPS
            },
        )
    }

    fn compile_with_flags(specification: Term, cflags: u32) -> Result<Self, EtsError> {
        let mut heap = VecHeap::new();
        let specification = copy_term(specification, &mut heap)?;
        Self::compile_in(heap, specification, cflags)
    }

    /// Compile a specification that already lives in `heap`, which the program then owns.
    // Port of erts/emulator/beam/erl_db_util.c (db_match_set_compile), OTP-29.1.1.
    fn compile_in(mut heap: VecHeap, specification: Term, cflags: u32) -> Result<Self, EtsError> {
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
                TermBuilder::new(&mut heap).tuple_from_fn(len, |_, _| {
                    let (arg, tail) = cons(args).unwrap();
                    args = tail;
                    arg
                })?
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
            _heap: Box::new(heap),
            clauses,
            num_bindings: compiled.num_bindings,
            stack_need: compiled.stack_need,
            trace,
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

    /// Run the first matching clause and copy its result into the caller's heap.
    pub fn run<H: HeapAlloc>(&self, object: Term, dst: &mut H) -> Result<Option<Term>, EtsError> {
        self.run_with_context(object, dst, &EmptyContext)
    }

    /// Run `ets:match_spec_run/2` over a list of objects.
    pub fn run_many<H: HeapAlloc>(
        &self,
        objects: &[Term],
        dst: &mut H,
    ) -> Result<Vec<Term>, EtsError> {
        let mut results = Vec::new();
        for &object in objects {
            if let Some(result) = self.run(object, dst)? {
                results.push(result);
            }
        }
        Ok(results)
    }

    /// Run a match program with process or tracing context supplied by the VM.
    pub fn run_with_context<H: HeapAlloc, C: MatchContext>(
        &self,
        object: Term,
        dst: &mut H,
        context: &C,
    ) -> Result<Option<Term>, EtsError> {
        // Trace callers supply the trace argument array. Table callers supply a term subject.
        // Port of erts/emulator/beam/erl_db_util.c (erts_call_trace), OTP-29.1.1.
        let trace_args = self.data().trace.then(|| proper_list(object)).transpose()?;
        let subject = if trace_args.is_some() {
            Term::NIL
        } else {
            object
        };
        self.runner()
            .run_with_context_sized(subject, dst, context, None, trace_args.as_deref())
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
            (BOUND, Some(least), Some(most)) if cmp(least, most) == Ordering::Equal => {
                TreeKeys::Bound(least)
            }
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
        // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (db_match_keeps_key).
        self.data().clauses.iter().all(|clause| {
            if clause.body.len() != 1 {
                return false;
            }
            if atom_name(clause.body[0]).as_deref() == Some("$_") {
                return true;
            }
            let Ok(match_key) = key_at(clause.head, keypos) else {
                return false;
            };
            let Ok(body_parts) = tuple(clause.body[0]) else {
                return false;
            };
            let (replacement, constant) =
                if body_parts.len() == 2 && atom_name(body_parts[0]).as_deref() == Some("const") {
                    (body_parts[1], true)
                } else if body_parts.len() == 1 && body_parts[0].classify() == TermKind::Tuple {
                    (body_parts[0], false)
                } else {
                    return false;
                };
            let Ok(replacement_key) = key_at(replacement, keypos) else {
                return false;
            };
            if match_eq_body(match_key, replacement_key, constant) {
                return true;
            }
            if constant {
                return false;
            }
            let Ok(element) = tuple(replacement_key) else {
                return false;
            };
            element.len() == 3
                && atom_name(element[0]).as_deref() == Some("element")
                && element[1].as_small() == i64::try_from(keypos).ok()
                && atom_name(element[2]).as_deref() == Some("$_")
        })
    }
}

impl MatchRunner<'_> {
    /// Run the match program and copy the result when the program matched.
    // Port of erts/emulator/beam/erl_db_util.c (db_match_dbterm_uncompressed and
    // db_prog_match's matchPushExpr), OTP-29.1.1. Only a returned row needs its copy layout.
    #[inline(always)]
    pub(in crate::db) fn run_with_context_sized<H: HeapAlloc, C: MatchContext>(
        &mut self,
        object: Term,
        dst: &mut H,
        context: &C,
        stored: Option<&StoredTerm>,
        trace_args: Option<&[Term]>,
    ) -> Result<Option<Term>, EtsError> {
        let (outcome, state) = self.run_program(object, trace_args, context);
        let result = match outcome {
            Ok(Some(result)) => {
                let copy = if result == object
                    && let Some(stored) = stored
                {
                    stored.copy_uncompressed(dst)
                } else {
                    copy_term(result, dst).map_err(EtsError::from)
                };
                copy.map(Some)
            }
            other => other,
        };
        state.cleanup_match_pseudo_process();
        result
    }

    /// Consume the result before resetting the match pseudo-process heap.
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match, ERTS_PAM_TMP_RESULT), OTP-29.1.1.
    pub(in crate::db) fn run_temporary<R, C: MatchContext>(
        &mut self,
        object: Term,
        context: &C,
        consume: impl FnOnce(Option<Term>) -> Result<R, EtsError>,
    ) -> Result<R, EtsError> {
        let (outcome, state) = self.run_program(object, None, context);
        let result = outcome.and_then(consume);
        state.cleanup_match_pseudo_process();
        result
    }

    #[inline(always)]
    fn run_program<C: MatchContext>(
        &mut self,
        object: Term,
        trace_args: Option<&[Term]>,
        context: &C,
    ) -> (Result<Option<Term>, EtsError>, &mut pam::PamState) {
        let state = self
            .state
            .as_deref_mut()
            .expect("live match pseudo process");
        let outcome = pam::db_prog_match(
            self.text,
            state,
            object,
            trace_args.unwrap_or_default(),
            context,
        );
        let result = outcome.map(|outcome| {
            let outcome = outcome?;
            if trace_args.is_some() && outcome.returned {
                // erts_call_trace uses the program's return value as the message payload.
                let _ = context.trace_operation("message", &[outcome.value]);
            }
            Some(outcome.value)
        });
        (result, state)
    }
}

fn key_at(term: Term, keypos: usize) -> Result<Term, EtsError> {
    tuple(term)?
        .get(keypos.checked_sub(1).ok_or(EtsError::BadArg)?)
        .copied()
        .ok_or(EtsError::BadArg)
}

fn match_eq_body(match_term: Term, body_term: Term, constant: bool) -> bool {
    let (Ok(match_owned), Ok(body_owned)) = (to_owned(match_term), to_owned(body_term)) else {
        return false;
    };
    owned_match_eq_body(&match_owned, &body_owned, constant)
}

/// Whether the body term rebuilds exactly the matched term.
// Port of erts/emulator/beam/erl_db_util.c (db_match_eq_body), OTP-29.1.1.
fn owned_match_eq_body(a: &OwnedTerm, b: &OwnedTerm, constant: bool) -> bool {
    match b {
        OwnedTerm::List { .. } => {
            let (Some((a_head, a_tail)), Some((b_head, b_tail))) = (uncons(a), uncons(b)) else {
                return false;
            };
            owned_match_eq_body(a_head, b_head, constant)
                && owned_match_eq_body(&a_tail, &b_tail, constant)
        }
        OwnedTerm::Tuple(body) => {
            let mut body = body.as_slice();
            if !constant {
                match body {
                    [OwnedTerm::Tuple(inner)] => body = inner.as_slice(),
                    [OwnedTerm::Atom(name), value] if name == "const" => {
                        return owned_match_eq_body(a, value, true);
                    }
                    _ => return false,
                }
            }
            let OwnedTerm::Tuple(head) = a else {
                return false;
            };
            head.len() == body.len()
                && head
                    .iter()
                    .zip(body)
                    .all(|(left, right)| owned_match_eq_body(left, right, constant))
        }
        OwnedTerm::Map(_) => false,
        OwnedTerm::Atom(name) => {
            a == b
                && !matches!(name.as_str(), "_" | "$$" | "$_")
                && !(constant && owned_is_variable(name))
        }
        _ => a == b,
    }
}

/// `db_is_variable(a) >= 0`: an atom `'$N'`.
fn owned_is_variable(name: &str) -> bool {
    name.strip_prefix('$').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// Split a list into its first cell's head and tail.
fn uncons(term: &OwnedTerm) -> Option<(&OwnedTerm, OwnedTerm)> {
    let OwnedTerm::List { elems, tail } = term else {
        return None;
    };
    let (head, rest) = elems.split_first()?;
    let rest = if rest.is_empty() {
        (**tail).clone()
    } else {
        OwnedTerm::List {
            elems: rest.to_vec(),
            tail: tail.clone(),
        }
    };
    Some((head, rest))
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

fn boolean(value: Term) -> Option<bool> {
    let atom = value.as_atom()?;
    let (true_atom, false_atom) = bool_atoms();
    if atom == true_atom {
        Some(true)
    } else if atom == false_atom {
        Some(false)
    } else {
        None
    }
}

fn integer(value: Term) -> Option<Term> {
    (value.as_small().is_some() || value.bignum_digit_count().is_some()).then_some(value)
}

fn float(value: Term) -> Option<f64> {
    value
        .float_value()
        .or_else(|| integer(value).and_then(big::to_double))
}

fn boxed_float(value: f64, scratch: &mut VecHeap) -> Result<Term, EtsError> {
    if !value.is_finite() {
        return Err(EtsError::BadArg);
    }
    Ok(TermBuilder::new(scratch).float(value))
}

fn integral_float_to_integer(value: f64, scratch: &mut VecHeap) -> Result<Term, EtsError> {
    big::from_double(value, scratch).map_err(arithmetic_error)
}

// Port of erts/emulator/beam/erl_arith.c (erts_shift), OTP-29.1.1.
fn shift_integer(
    value: Term,
    count: Term,
    right: bool,
    scratch: &mut VecHeap,
) -> Result<Term, EtsError> {
    let value = integer(value).ok_or(EtsError::BadArg)?;
    let count = integer(count).ok_or(EtsError::BadArg)?;
    let shift = if let Some(count) = count.as_small() {
        if right { -count } else { count }
    } else if right {
        if count.is_negative_bignum() {
            MAX_SMALL
        } else {
            MIN_SMALL
        }
    } else if count.is_negative_bignum() {
        MIN_SMALL
    } else {
        if big::compare(value, Term::small(0).unwrap()) == Some(Ordering::Equal) {
            return Ok(value);
        }
        return Err(EtsError::Term(arinsal_term::TermError::SystemLimit));
    };
    if let Some(value) = value.as_small() {
        if shift == 0 || value == 0 {
            return Ok(Term::small(value).unwrap());
        }
        if shift < 0 {
            let right = -shift;
            let result = if right >= 59 {
                if value < 0 { -1 } else { 0 }
            } else {
                value >> right
            };
            return Ok(Term::small(result).unwrap());
        }
        if shift < 59 {
            let result = i128::from(value) << shift;
            if (i128::from(MIN_SMALL)..=i128::from(MAX_SMALL)).contains(&result) {
                return Ok(Term::small(result as i64).unwrap());
            }
        }
    }
    big::lshift(value, shift, scratch).map_err(arithmetic_error)
}

fn map_get(key: Term, map: Term, _scratch: &mut VecHeap) -> Result<Option<Term>, EtsError> {
    if map.classify() != TermKind::Map {
        return Err(EtsError::BadArg);
    }
    // SAFETY: the match source or scratch heap owns the map and its keys.
    if let Some(flat) = unsafe { map.flatmap_ref() } {
        return Ok(flat.get(key));
    }
    // Port of erts/emulator/beam/erl_map.c (erts_maps_get), OTP-29.1.1.
    // Keep HAMT lookups logarithmic instead of decoding and scanning the whole map per key.
    arinsal_maps::get(map, key).map_err(|_| EtsError::BadArg)
}

// Port of erts/emulator/beam/erl_utils.h (erts_cmp), OTP-29.1.1.
#[inline(always)]
fn guard_cmp(left: Term, right: Term) -> Ordering {
    match (left.as_small(), right.as_small()) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => cmp(left, right),
    }
}

/// Evaluate an already-argument-evaluated guard BIF.
// Port of erts/emulator/beam/erl_db_util.c (guard_tab), OTP-29.1.1.
#[inline(always)]
fn builtin(name: &str, args: &[Term], scratch: &mut VecHeap) -> Result<Term, EtsError> {
    let a = args[0];
    let result = match name {
        // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (matchCmp).
        "==" => truth(guard_cmp(a, args[1]) == Ordering::Equal),
        "/=" => truth(guard_cmp(a, args[1]) != Ordering::Equal),
        // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (matchEq).
        "=:=" => truth(exact_eq(a, args[1])),
        "=/=" => truth(!exact_eq(a, args[1])),
        ">" => truth(guard_cmp(a, args[1]) == Ordering::Greater),
        ">=" => truth(guard_cmp(a, args[1]) != Ordering::Less),
        "<" => truth(guard_cmp(a, args[1]) == Ordering::Less),
        "=<" => truth(guard_cmp(a, args[1]) != Ordering::Greater),
        "+" | "-" | "*" => {
            if args.len() == 1 {
                if name == "+" {
                    // Port of erts/emulator/beam/erl_db_util.c (guard_tab), OTP-29.1.1:
                    // the unary plus BIF accepts numbers only, even though it returns them intact.
                    if integer(a).is_some() || float(a).is_some() {
                        a
                    } else {
                        return Err(EtsError::BadArg);
                    }
                } else if let Some(n) = integer(a) {
                    big::sub(Term::small(0).unwrap(), n, scratch).map_err(arithmetic_error)?
                } else {
                    boxed_float(-float(a).ok_or(EtsError::BadArg)?, scratch)?
                }
            } else if let (Some(lhs), Some(rhs)) = (integer(a), integer(args[1])) {
                match name {
                    "+" => big::add(lhs, rhs, scratch),
                    "-" => big::sub(lhs, rhs, scratch),
                    _ => big::mul(lhs, rhs, scratch),
                }
                .map_err(arithmetic_error)?
            } else {
                let lhs = float(a).ok_or(EtsError::BadArg)?;
                let rhs = float(args[1]).ok_or(EtsError::BadArg)?;
                boxed_float(
                    match name {
                        "+" => lhs + rhs,
                        "-" => lhs - rhs,
                        _ => lhs * rhs,
                    },
                    scratch,
                )?
            }
        }
        "/" => boxed_float(
            float(a).ok_or(EtsError::BadArg)? / float(args[1]).ok_or(EtsError::BadArg)?,
            scratch,
        )?,
        "not" => truth(!boolean(a).ok_or(EtsError::BadArg)?),
        // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (dmc_and).
        "and" | "or" => {
            let mut result = name == "and";
            for &argument in args {
                let value = boolean(argument).ok_or(EtsError::BadArg)?;
                if name == "and" {
                    result &= value;
                } else {
                    result |= value;
                }
            }
            truth(result)
        }
        "xor" => {
            truth(boolean(a).ok_or(EtsError::BadArg)? ^ boolean(args[1]).ok_or(EtsError::BadArg)?)
        }
        // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (guard_tab type tests).
        "is_atom" => truth(a.classify() == TermKind::Atom),
        "is_integer" if args.len() == 1 => truth(integer(a).is_some()),
        "is_integer" => {
            let lower = integer(args[1]).ok_or(EtsError::BadArg)?;
            let upper = integer(args[2]).ok_or(EtsError::BadArg)?;
            truth(integer(a).is_some_and(|value| {
                big::compare(lower, value) != Some(Ordering::Greater)
                    && big::compare(value, upper) != Some(Ordering::Greater)
            }))
        }
        "is_float" => {
            truth(a.classify() == TermKind::Number && a.header().is_some_and(|h| h & 63 == 24))
        }
        "is_number" => truth(a.classify() == TermKind::Number),
        "is_tuple" => truth(a.classify() == TermKind::Tuple),
        "is_list" => truth(matches!(a.classify(), TermKind::List | TermKind::Nil)),
        "is_bitstring" => truth(a.classify() == TermKind::Bitstring),
        "is_map" => truth(a.classify() == TermKind::Map),
        "is_binary" => truth(
            a.classify() == TermKind::Bitstring && {
                // SAFETY: the source or scratch heap retains the binary allocation.
                unsafe { a.binary_ref() }.is_some_and(|b| b.bit_len().is_multiple_of(8))
            },
        ),
        "is_boolean" => truth(boolean(a).is_some()),
        "is_reference" => truth(a.classify() == TermKind::Ref),
        "is_pid" => truth(a.classify() == TermKind::Pid),
        "is_port" => truth(a.classify() == TermKind::Port),
        "is_function" if args.len() == 1 => truth(a.classify() == TermKind::Fun),
        "is_function" => {
            let arity = integer(args[1]).ok_or(EtsError::BadArg)?;
            if big::compare(arity, Term::small(0).unwrap()) == Some(Ordering::Less) {
                return Err(EtsError::BadArg);
            }
            // SAFETY: the match source or scratch heap owns the fun.
            truth(unsafe { a.fun_ref() }.is_some_and(|fun| match fun {
                arinsal_term::FunRef::Local { entry, .. } => {
                    big::compare(arity, Term::small(entry.arity as i64).unwrap())
                        == Some(Ordering::Equal)
                }
                arinsal_term::FunRef::Export { entry } => {
                    big::compare(arity, Term::small(entry.arity() as i64).unwrap())
                        == Some(Ordering::Equal)
                }
            }))
        }
        "is_record" => {
            if args[1].as_atom().is_none()
                || (args[2].as_atom().is_none() && args[2].as_small().is_none())
            {
                return Err(EtsError::BadArg);
            }
            truth(
                a.classify() == TermKind::Tuple
                    && args[2].as_small().is_some_and(|size| {
                        size >= 1
                            && tuple(a).is_ok_and(|elements| {
                                elements.len() == size as usize && exact_eq(elements[0], args[1])
                            })
                    }),
            )
        }
        "tuple_size" => Term::small(tuple(a)?.len() as i64).ok_or(EtsError::BadArg)?,
        "size" => match a.classify() {
            TermKind::Tuple => Term::small(tuple(a)?.len() as i64).ok_or(EtsError::BadArg)?,
            TermKind::Bitstring => {
                // SAFETY: the source or scratch heap retains the binary allocation.
                let bits = unsafe { a.binary_ref() }.ok_or(EtsError::BadArg)?.bit_len();
                if !bits.is_multiple_of(8) {
                    return Err(EtsError::BadArg);
                }
                Term::small((bits / 8) as i64).ok_or(EtsError::BadArg)?
            }
            _ => return Err(EtsError::BadArg),
        },
        "map_size" => {
            if a.classify() != TermKind::Map {
                return Err(EtsError::BadArg);
            }
            // SAFETY: map heads store their entry count in word one and remain live.
            let size = unsafe { *a.raw_ptr().add(1) };
            Term::small(size as i64).ok_or(EtsError::BadArg)?
        }
        "map_get" => map_get(a, args[1], scratch)?.ok_or(EtsError::BadArg)?,
        "is_map_key" => truth(map_get(a, args[1], scratch)?.is_some()),
        "byte_size" | "bit_size" => {
            // SAFETY: the match source or scratch heap owns the bitstring.
            let bits = unsafe { a.binary_ref() }.ok_or(EtsError::BadArg)?.bit_len();
            if name == "byte_size" && !bits.is_multiple_of(8) {
                return Err(EtsError::BadArg);
            }
            TermBuilder::new(scratch).int_from_u64(if name == "bit_size" {
                bits as u64
            } else {
                (bits / 8) as u64
            })
        }
        "length" => Term::small(proper_list(a)?.len() as i64).ok_or(EtsError::BadArg)?,
        "hd" => {
            // SAFETY: the source or scratch heap retains the cons cell.
            unsafe { a.cons_ref() }.ok_or(EtsError::BadArg)?.0
        }
        "tl" => {
            // SAFETY: the source or scratch heap retains the cons cell.
            unsafe { a.cons_ref() }.ok_or(EtsError::BadArg)?.1
        }
        "max" => {
            if cmp(a, args[1]) == Ordering::Less {
                args[1]
            } else {
                a
            }
        }
        "min" => {
            if cmp(a, args[1]) == Ordering::Greater {
                args[1]
            } else {
                a
            }
        }
        "div" | "rem" => {
            let lhs = integer(a).ok_or(EtsError::BadArg)?;
            let rhs = integer(args[1]).ok_or(EtsError::BadArg)?;
            if big::compare(rhs, Term::small(0).unwrap()) == Some(Ordering::Equal) {
                return Err(EtsError::BadArg);
            }
            let (quotient, remainder) =
                big::div_rem(lhs, rhs, scratch).map_err(arithmetic_error)?;
            if name == "div" { quotient } else { remainder }
        }
        "band" | "bor" | "bxor" => {
            let lhs = integer(a).ok_or(EtsError::BadArg)?;
            let rhs = integer(args[1]).ok_or(EtsError::BadArg)?;
            match name {
                "band" => big::band(lhs, rhs, scratch),
                "bor" => big::bor(lhs, rhs, scratch),
                _ => big::bxor(lhs, rhs, scratch),
            }
            .map_err(arithmetic_error)?
        }
        "bnot" => {
            big::bnot(integer(a).ok_or(EtsError::BadArg)?, scratch).map_err(arithmetic_error)?
        }
        "bsl" | "bsr" => shift_integer(a, args[1], name == "bsr", scratch)?,
        "abs" => {
            if let Some(value) = integer(a) {
                if integer_is_negative(value) {
                    big::copy_sign(value, false, scratch).map_err(arithmetic_error)?
                } else {
                    value
                }
            } else {
                boxed_float(float(a).ok_or(EtsError::BadArg)?.abs(), scratch)?
            }
        }
        "float" => boxed_float(float(a).ok_or(EtsError::BadArg)?, scratch)?,
        "round" | "trunc" | "ceil" | "floor" => {
            if let Some(value) = integer(a) {
                value
            } else {
                let value = float(a).ok_or(EtsError::BadArg)?;
                let rounded = match name {
                    "round" => value.round(),
                    "trunc" => value.trunc(),
                    "ceil" => value.ceil(),
                    _ => value.floor(),
                };
                integral_float_to_integer(rounded, scratch)?
            }
        }
        // Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1 (guard_tab element/2).
        "element" => {
            let index = a.as_small().ok_or(EtsError::BadArg)?;
            if index <= 0 {
                return Err(EtsError::BadArg);
            }
            *tuple(args[1])?
                .get(index as usize - 1)
                .ok_or(EtsError::BadArg)?
        }
        "binary_part" => {
            let (start, length) = if args.len() == 2 {
                let pair = tuple(args[1])?;
                if pair.len() != 2 {
                    return Err(EtsError::BadArg);
                }
                (integer(pair[0]), integer(pair[1]))
            } else {
                (integer(args[1]), integer(args[2]))
            };
            let start = start.and_then(big::to_i64).ok_or(EtsError::BadArg)?;
            let length = length.and_then(big::to_i64).ok_or(EtsError::BadArg)?;
            let actual_start = start.checked_add(length.min(0)).ok_or(EtsError::BadArg)?;
            if actual_start < 0 {
                return Err(EtsError::BadArg);
            }
            let length = length.unsigned_abs() as usize;
            let start_bits = (actual_start as usize)
                .checked_mul(8)
                .ok_or(EtsError::BadArg)?;
            let length_bits = length.checked_mul(8).ok_or(EtsError::BadArg)?;
            TermBuilder::new(scratch).sub_binary(a, start_bits, length_bits)?
        }
        _ => return Err(EtsError::Unsupported("match specification expression")),
    };
    Ok(result)
}

/// Whether `term` is a boxed float.
fn is_float_term(term: Term) -> bool {
    term.classify() == TermKind::Number && term.header().is_some_and(|h| h & 63 == 24)
}

/// The IEEE bits of a float term, as `matchEqFloat` compares them.
fn float_bits(term: Term) -> Result<u64, EtsError> {
    float(term).map(f64::to_bits).ok_or(EtsError::BadArg)
}
