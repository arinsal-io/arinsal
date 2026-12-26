//! Match program interpreter.
//!
//! Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.

use super::cons;
use super::dmc;
use super::{MatchProgram, bool_term, float_bits, is_float_term};
use crate::erl_process::ProcPtr;
use arinsal_term::raw::Tuple;
use arinsal_term::{
    HeapAlloc, ProcessHeap, Term, TermBuilder, TermKind, copy_object_x, copy_term, exact_eq,
    size_object,
};

// Port of erts/emulator/beam/erl_db_util.c (HEAP_XTRA), OTP-29.1.1.
pub(super) const HEAP_XTRA: usize = 100;

/// `am_EXIT`, the result of a failed guard BIF under `catch`. `EXIT_2` is the atom `EXIT`;
/// the generated `EXIT` is `exit`.
const fn exit_atom() -> Term {
    Term::atom(arinsal_term::atoms::EXIT_2)
}

/// `matchConsA` and `matchConsB`: `CONS`.
#[inline(always)]
fn build_cons(heap: &mut ProcessHeap, car: Term, cdr: Term) -> Term {
    heap.halloc_with_extra(2, HEAP_XTRA).cons_at(car, cdr)
}

/// `*--esp`, `n` times: the elements of a tuple and the values of a map are on the stack in
/// reverse.
#[inline(always)]
fn popped_terms(esp: *const u64, n: usize) -> impl ExactSizeIterator<Item = Term> {
    (0..n).map(move |i| super::raw::stack_term_at(esp.wrapping_sub(i + 1)))
}

/// `matchMkTuple`: a tuple of the `n` terms below `esp`.
#[inline(always)]
fn build_tuple(heap: &mut ProcessHeap, esp: *const u64, n: usize) -> Term {
    if n == 0 {
        return arinsal_term::global_empty_tuple();
    }
    let mut builder = TermBuilder::new(heap);
    let mut ehp = builder.reserve_boxed_words(n + 1, HEAP_XTRA);
    ehp.write_header(arinsal_term::raw::make_arityval(n));
    for element in popped_terms(esp, n) {
        ehp.write_term(element);
    }
    ehp.finish()
}

/// `matchMkFlatMap`: a map of the fresh key tuple `keys` and the `n` values below `esp`.
#[inline(never)]
fn build_flatmap(heap: &mut ProcessHeap, keys: Term, esp: *const u64, n: usize) -> Term {
    TermBuilder::new(heap).flatmap_with_key_tuple_usort(keys, popped_terms(esp, n), HEAP_XTRA)
}

/// `matchCaller`: `{M, F, A}` of the return address at `c_p->stop[0]`.
#[cold]
#[inline(never)]
fn build_caller(heap: &mut ProcessHeap, c_p: &crate::Process) -> Term {
    let Some(caller) = crate::trace::match_caller(c_p) else {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    };
    heap.halloc_with_extra(4, HEAP_XTRA)
        .tuple3_at(caller.module, caller.function, caller.arity)
}

/// `matchCallerLine`: `{M, F, A, {File, Line} | undefined}`.
#[cold]
#[inline(never)]
fn build_caller_line(heap: &mut ProcessHeap, c_p: &crate::Process) -> Term {
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let Some(caller) = crate::trace::match_caller(c_p) else {
        return undefined;
    };
    let words = if caller.location.is_some() { 8 } else { 5 };
    let mut ehp = heap.halloc_with_extra(words, HEAP_XTRA);
    let tuple = ehp.take(5);
    let location = match caller.location {
        None => undefined,
        Some((file, line)) => ehp.tuple2_at(file, line),
    };
    tuple.tuple4_at(caller.module, caller.function, caller.arity, location)
}

/// `dpm_array_to_list`.
#[inline(never)]
fn array_to_list(array: &[Term], heap: &mut ProcessHeap) -> Term {
    let mut hp = heap.halloc_with_extra(array.len() * 2, HEAP_XTRA);
    array
        .iter()
        .rev()
        .fold(Term::NIL, |tail, &arg| hp.take(2).cons_at(arg, tail))
}

/// `matchEqRef`: the words of the reference at `pc` when `value` is equal to it. Cold: few
/// patterns name a reference, and its call takes registers of the loop of [`db_prog_match`].
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchEqRef), OTP-29.1.1.
#[cold]
#[inline(never)]
fn match_eq_ref(pc: *const u64, value: Term) -> Option<usize> {
    let (literal, words) = super::raw::inline_ref(pc);
    (value.classify() == TermKind::Ref && exact_eq(literal, value)).then_some(words)
}

/// `MATCH_SET_RETURN_TRACE`: return trace requested.
// Port of erts/emulator/beam/global.h, OTP-29.1.1.
pub(crate) const MATCH_SET_RETURN_TRACE: u32 = 0x1;
/// `MATCH_SET_EXCEPTION_TRACE`: exception trace requested.
pub(crate) const MATCH_SET_EXCEPTION_TRACE: u32 = 0x4;

/// `seq_trace_fake`: the value of one token component, for `erlang:match_spec_test/3`.
// Port of erts/emulator/beam/erl_db_util.c (seq_trace_fake), OTP-29.1.1.
fn seq_trace_fake(c_p: &mut crate::CP<'_>, arg1: Term) -> Term {
    let result = crate::seq_trace::info(c_p, arg1);
    match Tuple::try_from(result) {
        Ok(tuple) if tuple.arity() == 2 => tuple.get(1).expect("element 2"),
        _ => result,
    }
}

/// `ERTS_PAM_TMP_RESULT`: the result is consumed before the pseudo process is cleaned up.
// Port of erts/emulator/beam/global.h (enum erts_pam_run_flags), OTP-29.1.1.
pub(crate) const ERTS_PAM_TMP_RESULT: u32 = 1;
/// `ERTS_PAM_COPY_RESULT`: the body builds its result on `c_p`.
pub(crate) const ERTS_PAM_COPY_RESULT: u32 = 2;
/// `ERTS_PAM_IGNORE_TRACE_SILENT`: `{silent, _}` changes nothing (`erlang:match_spec_test/3`).
pub(crate) const ERTS_PAM_IGNORE_TRACE_SILENT: u32 = 8;
/// `ERTS_PAM_CONTIGUOUS_TUPLE`: the argument is an unpacked `DbTerm`.
pub(super) const ERTS_PAM_CONTIGUOUS_TUPLE: u32 = 4;

/// What [`ProgramRun::db_prog_match`] needs besides the term: the program and the pseudo process
/// of this thread. OTP looks this up again for each row of a table; a scan keeps it.
pub(in crate::db) struct ProgramRun<'a> {
    c_p: Option<ProcPtr>,
    program: &'a super::MatchProg,
    text: *const u64,
    mpsp: super::raw::MatchPseudoProcessPtr,
    esdp: Option<&'static crate::ErtsSchedulerData>,
    current_scheduled: Option<ProcPtr>,
}

impl<'a> ProgramRun<'a> {
    /// The beginning of `db_prog_match`.
    // Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn new(c_p: Option<ProcPtr>, bprog: &'a MatchProgram) -> Self {
        let (program, text) = super::raw::binary_to_match_prog(bprog);
        let mpsp = super::raw::get_match_pseudo_process(
            c_p.as_ref().map(ProcPtr::process),
            program.heap_size,
        );
        let esdp = crate::sched_data_key::erts_get_scheduler_data_ref();
        Self {
            c_p,
            program,
            text,
            mpsp,
            esdp,
            current_scheduled: esdp.and_then(crate::ErtsSchedulerData::current_process),
        }
    }

    /// Before the program runs again: free what it built for the last row.
    #[inline(always)]
    pub(super) fn cleanup(&mut self) {
        self.mpsp.get_mut().cleanup();
    }

    /// Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.
    ///
    /// The guard BIFs run with `c_p = psp`, the pseudo process, which `esdp->current_process` names
    /// for the run (:2256, :3138). After `matchCatch` under `ERTS_PAM_COPY_RESULT` the program
    /// builds on `c_p` (`build_proc = c_p`, :3100) and `esdp->current_process` is `c_p`.
    ///
    /// `term` is the object for table programs; `array` holds the call arguments for trace
    /// programs. `ERTS_PAM_CONTIGUOUS_TUPLE` identifies the tuple of an expanded DbTerm.
    /// Returns `THE_NON_VALUE` when no clause matched.
    ///
    /// The loop runs for every row of a scanned table, and `pc`, `ep` and `esp` are used by nearly
    /// every instruction, so they have to stay in registers. The compiler weighs all instructions
    /// alike: those that only the programs of trace patterns contain are marked with `cold_path`.
    #[allow(clippy::too_many_arguments)] // The arguments of erts db_prog_match.
    #[inline(always)]
    pub(super) fn db_prog_match(
        &mut self,
        self_: ProcPtr,
        term: Term,
        array: &[Term],
        in_flags: u32,
        return_flags: &mut u32,
    ) -> Term {
        debug_assert!(self.c_p.is_some() || in_flags & ERTS_PAM_COPY_RESULT == 0);
        let (c_p, program, text) = (self.c_p, self.program, self.text);
        let (esdp, current_scheduled) = (self.esdp, self.current_scheduled);
        debug_assert!(
            esdp.and_then(crate::ErtsSchedulerData::current_process) == current_scheduled
        );
        let mpsp = self.mpsp.get_mut();
        let mut c_p = c_p.map(|process| crate::CP::bif_p(process.task_ptr().cast()));
        let arity = array.len();
        let copy_result = in_flags & ERTS_PAM_COPY_RESULT != 0;
        let trace_session = program.trace_session;
        let (psp, mut variables, stack_base) = mpsp.parts(program);
        // Port of erts/emulator/beam/erl_db_util.c (db_prog_match): the pseudo-process retains
        // its variable and stack arrays across objects, and matchBind initializes each binding.
        let true_term = bool_term(true);
        let false_term = bool_term(false);
        let fail_term = exit_atom();
        *return_flags = 0;
        let mut pc = text;
        let outcome = 'restart: loop {
            let mut ep = std::ptr::from_ref(&term).cast::<u64>();
            let mut esp = stack_base;
            let mut sp = stack_base.cast::<*const u64>();
            let mut ret = true_term;
            let mut do_catch = false;
            let mut fail_label = -1_i32;
            // Port of erts/emulator/beam/erl_db_util.c:2256 (db_prog_match), OTP-29.1.1.
            let mut build_proc = crate::CP::bif_p(psp.task_ptr().cast());
            // `esdp->current_process = psp;`
            if let Some(esdp) = esdp {
                esdp.set_current_process(Some(psp));
            }
            // `FAIL()`: leave the instruction loop with `false`.
            let success = 'exec: loop {
                // `pc` is at the last word read and moves on when the instruction ends: `*pc++` for
                // each word makes the compiler carry two copies of it.
                let op = super::raw::op_at(pc);
                macro_rules! fail {
                    () => {
                        break 'exec false
                    };
                }
                macro_rules! operand {
                    () => {{
                        pc = pc.wrapping_add(1);
                        super::raw::word_at(pc)
                    }};
                }
                macro_rules! push_esp {
                    ($value:expr) => {{
                        super::raw::write_term(esp, $value);
                        esp = esp.wrapping_add(1);
                    }};
                }
                macro_rules! push_sp {
                    ($value:expr) => {{
                        super::raw::write_pointer(sp.cast::<u64>(), $value);
                        sp = sp.wrapping_add(1);
                    }};
                }
                macro_rules! top_esp {
                    () => {{ super::raw::term_mut(esp.wrapping_sub(1)) }};
                }
                macro_rules! deref {
                    () => {{ super::raw::term_at(ep) }};
                }
                macro_rules! pop {
                    () => {{
                        esp = esp.wrapping_sub(1);
                        super::raw::term_at(esp)
                    }};
                }
                // `build_proc`: the pseudo process, `c_p` once `matchCatch` switched to it.
                macro_rules! build_proc {
                    () => {
                        build_proc.heap_mut()
                    };
                }
                macro_rules! bif_result {
                    ($call:expr) => {{
                        let result = $call;
                        if result.is_non_value() {
                            if !do_catch {
                                fail!();
                            }
                            fail_term
                        } else {
                            result
                        }
                    }};
                }
                match op {
                    dmc::MATCH_TRY_ME_ELSE => fail_label = operand!() as i32,
                    dmc::MATCH_ARRAY => {
                        std::hint::cold_path();
                        let n = operand!() as usize;
                        // Only when tracing: always the first instruction.
                        if n != arity {
                            fail!();
                        }
                        ep = array.as_ptr().cast::<u64>();
                    }
                    dmc::MATCH_ARRAY_PREFIX => {
                        std::hint::cold_path();
                        let n = operand!() as usize;
                        if n > arity {
                            fail!();
                        }
                        ep = array.as_ptr().cast::<u64>();
                    }
                    dmc::MATCH_ARRAY_BIND => {
                        std::hint::cold_path();
                        let n = operand!() as usize;
                        variables.write(n, array_to_list(array, build_proc!()))
                    }
                    dmc::MATCH_TUPLE => {
                        let n = operand!() as usize;
                        let value = deref!();
                        match Tuple::try_from(value) {
                            Ok(view) if view.arity() == n => ep = view.elements_ptr().cast(),
                            _ => fail!(),
                        }
                    }
                    dmc::MATCH_PUSH_T => {
                        let n = operand!() as usize;
                        let value = deref!();
                        match Tuple::try_from(value) {
                            Ok(view) if view.arity() == n => {
                                push_sp!(view.elements_ptr().cast());
                                ep = ep.wrapping_add(1);
                            }
                            _ => fail!(),
                        }
                    }
                    dmc::MATCH_LIST => {
                        let value = deref!();
                        match cons(value) {
                            Some(_) => ep = (value.word() & !7) as *const u64,
                            None => fail!(),
                        }
                    }
                    dmc::MATCH_PUSH_L => {
                        let value = deref!();
                        match cons(value) {
                            Some(_) => {
                                push_sp!((value.word() & !7) as *const u64);
                                ep = ep.wrapping_add(1);
                            }
                            None => fail!(),
                        }
                    }
                    dmc::MATCH_MAP => {
                        let n = operand!() as usize;
                        let value = deref!();
                        if value.classify() != TermKind::Map
                            || arinsal_maps::size(value).expect("live map term") < n
                        {
                            fail!();
                        }
                        ep = (value.word() & !7) as *const u64;
                    }
                    dmc::MATCH_PUSH_M => {
                        let n = operand!() as usize;
                        let value = deref!();
                        if value.classify() != TermKind::Map
                            || arinsal_maps::size(value).expect("live map term") < n
                        {
                            fail!();
                        }
                        push_sp!((value.word() & !7) as *const u64);
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_KEY => {
                        let key = super::raw::term(operand!());
                        let map = super::raw::boxed_term(ep);
                        let map =
                            arinsal_maps::checked_map(map).expect("matchMap validated the map");
                        match map.get_ptr(key) {
                            Some(value) => {
                                push_sp!(ep);
                                ep = value.as_ptr().cast_const().cast();
                            }
                            None => fail!(),
                        }
                    }
                    dmc::MATCH_POP => {
                        sp = sp.wrapping_sub(1);
                        ep = super::raw::pointer_at(sp.cast::<u64>());
                    }
                    dmc::MATCH_SWAP => {
                        let top = sp.wrapping_sub(1).cast::<u64>();
                        let below = sp.wrapping_sub(2).cast::<u64>();
                        let top_value = super::raw::pointer_at(top);
                        let below_value = super::raw::pointer_at(below);
                        super::raw::write_pointer(top, below_value);
                        super::raw::write_pointer(below, top_value);
                    }
                    dmc::MATCH_BIND => {
                        let n = operand!() as usize;
                        variables.write(n, deref!());
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_CMP => {
                        let n = operand!() as usize;
                        if !exact_eq(variables.read(n), deref!()) {
                            fail!();
                        }
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_EQ_BIN => {
                        let t = super::raw::term(operand!());
                        if !exact_eq(t, deref!()) {
                            fail!();
                        }
                        ep = ep.wrapping_add(1);
                    }
                    // `EQ`, not the words: a magic reference has its off-heap link in them.
                    dmc::MATCH_EQ_REF => {
                        let Some(words) = match_eq_ref(pc.wrapping_add(1), deref!()) else {
                            fail!();
                        };
                        pc = pc.wrapping_add(words);
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_EQ_BIG => {
                        let literal = pc.wrapping_add(1);
                        let header = super::raw::word_at(literal);
                        let words = arinsal_term::raw::boxed_object_word_count(header)
                            .expect("compiled match literal has a valid boxed header");
                        let value = deref!();
                        if value.classify() != TermKind::Number
                            || is_float_term(value)
                            || !super::raw::boxed_words_equal(value, literal, words)
                        {
                            fail!();
                        }
                        pc = pc.wrapping_add(words);
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_EQ_FLOAT => {
                        let bits = operand!();
                        let value = deref!();
                        if !is_float_term(value)
                            || float_bits(value).expect("live float term") != bits
                        {
                            fail!();
                        }
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_EQ => {
                        let t = super::raw::term(operand!());
                        if t != deref!() {
                            fail!();
                        }
                        ep = ep.wrapping_add(1);
                    }
                    dmc::MATCH_SKIP => ep = ep.wrapping_add(1),
                    // Here come the guard and body instructions.
                    dmc::MATCH_PUSH_C => {
                        let constant = super::raw::term(operand!());
                        if copy_result && do_catch && !constant.is_immed() {
                            push_esp!(copy_term(constant, build_proc!()));
                        } else {
                            push_esp!(constant);
                        }
                    }
                    dmc::MATCH_CONS_A => {
                        let tail = pop!();
                        let head = top_esp!();
                        *head = build_cons(build_proc!(), *head, tail);
                    }
                    dmc::MATCH_CONS_B => {
                        let head = pop!();
                        let tail = top_esp!();
                        *tail = build_cons(build_proc!(), head, *tail);
                    }
                    dmc::MATCH_MK_TUPLE => {
                        let n = operand!() as usize;
                        let tuple = build_tuple(build_proc!(), esp, n);
                        esp = esp.wrapping_sub(n);
                        push_esp!(tuple);
                    }
                    dmc::MATCH_MK_FLATMAP => {
                        let n = operand!() as usize;
                        let keys = pop!();
                        let map = build_flatmap(build_proc!(), keys, esp, n);
                        esp = esp.wrapping_sub(n);
                        push_esp!(map);
                    }
                    dmc::MATCH_MK_HASHMAP => {
                        let n = operand!() as usize;
                        esp = esp.wrapping_sub(2 * n);
                        let pairs = super::raw::terms(esp, 2 * n).as_chunks::<2>().0;
                        push_esp!(super::raw::match_mk_hashmap(build_proc!(), pairs));
                    }
                    dmc::MATCH_CALL0 => {
                        let bif = super::raw::guard_entry(operand!());
                        let mut bif_args = [Term::NON_VALUE; 3];
                        let value = bif_result!(super::raw::call_bif(
                            bif,
                            build_proc!(),
                            bif_args.as_mut_ptr()
                        ));
                        push_esp!(value);
                    }
                    dmc::MATCH_CALL1 => {
                        let bif = super::raw::guard_entry(operand!());
                        let value = bif_result!(super::raw::call_bif(
                            bif,
                            build_proc!(),
                            esp.wrapping_sub(1).cast()
                        ));
                        *top_esp!() = value;
                    }
                    dmc::MATCH_CALL2 => {
                        let bif = super::raw::guard_entry(operand!());
                        let mut bif_args = [
                            super::raw::stack_term_at(esp.wrapping_sub(1)),
                            super::raw::stack_term_at(esp.wrapping_sub(2)),
                            Term::NON_VALUE,
                        ];
                        let value = bif_result!(super::raw::call_bif(
                            bif,
                            build_proc!(),
                            bif_args.as_mut_ptr()
                        ));
                        esp = esp.wrapping_sub(1);
                        super::raw::write_term(esp.wrapping_sub(1), value);
                    }
                    dmc::MATCH_CALL3 => {
                        let bif = super::raw::guard_entry(operand!());
                        let mut bif_args = [
                            super::raw::stack_term_at(esp.wrapping_sub(1)),
                            super::raw::stack_term_at(esp.wrapping_sub(2)),
                            super::raw::stack_term_at(esp.wrapping_sub(3)),
                        ];
                        let value = bif_result!(super::raw::call_bif(
                            bif,
                            build_proc!(),
                            bif_args.as_mut_ptr()
                        ));
                        esp = esp.wrapping_sub(2);
                        super::raw::write_term(esp.wrapping_sub(1), value);
                    }
                    dmc::MATCH_PUSH_V_RESULT => {
                        let n = operand!() as usize;
                        if copy_result {
                            // Port of erl_db_util.c (matchPushVResult), OTP-29.1.1.
                            variables.write(
                                n,
                                copy_object_x(variables.read(n), build_proc!(), HEAP_XTRA),
                            );
                        }
                        push_esp!(variables.read(n));
                    }
                    dmc::MATCH_PUSH_V => {
                        let n = operand!() as usize;
                        push_esp!(variables.read(n));
                    }
                    dmc::MATCH_PUSH_EXPR => {
                        if copy_result {
                            // Port of erl_db_util.c (matchPushExpr), OTP-29.1.1.
                            let size = size_object(term);
                            let build_proc = build_proc!();
                            let mut hp = build_proc.alloc_halloc_with_extra(size, HEAP_XTRA);
                            push_esp!(super::raw::copy_match_expr(
                                term,
                                size,
                                &mut hp,
                                build_proc,
                                in_flags & ERTS_PAM_CONTIGUOUS_TUPLE != 0,
                            ));
                        } else {
                            push_esp!(term);
                        }
                    }
                    dmc::MATCH_PUSH_ARRAY_AS_LIST | dmc::MATCH_PUSH_ARRAY_AS_LIST_U => {
                        std::hint::cold_path();
                        push_esp!(array_to_list(array, build_proc!()));
                    }
                    dmc::MATCH_TRUE => {
                        if pop!() != true_term {
                            fail!();
                        }
                    }
                    dmc::MATCH_OR | dmc::MATCH_AND => {
                        let n = operand!() as usize;
                        let and = op == dmc::MATCH_AND;
                        let (neutral, absorbing) = if and {
                            (true_term, false_term)
                        } else {
                            (false_term, true_term)
                        };
                        let mut result = neutral;
                        let mut remaining = n;
                        while remaining > 0 {
                            remaining -= 1;
                            let value = pop!();
                            if value == absorbing {
                                result = absorbing;
                            } else if value != neutral {
                                // `esp -= n`: drop the operands not yet looked at.
                                esp = esp.wrapping_sub(remaining);
                                if do_catch {
                                    result = fail_term;
                                    break;
                                }
                                fail!();
                            }
                        }
                        push_esp!(result);
                    }
                    dmc::MATCH_OR_ELSE => {
                        let n = operand!() as usize;
                        let value = pop!();
                        if value == true_term {
                            push_esp!(value);
                            pc = pc.wrapping_add(n);
                        } else if value != false_term {
                            if do_catch {
                                push_esp!(fail_term);
                                pc = pc.wrapping_add(n);
                            } else {
                                fail!();
                            }
                        }
                    }
                    dmc::MATCH_AND_ALSO => {
                        let n = operand!() as usize;
                        let value = pop!();
                        if value == false_term {
                            push_esp!(value);
                            pc = pc.wrapping_add(n);
                        } else if value != true_term {
                            if do_catch {
                                push_esp!(fail_term);
                                pc = pc.wrapping_add(n);
                            } else {
                                fail!();
                            }
                        }
                    }
                    dmc::MATCH_JUMP => {
                        let n = operand!() as usize;
                        pc = pc.wrapping_add(n);
                    }
                    // `*esp++ = self->common.id;`
                    dmc::MATCH_SELF => push_esp!(self_.process().id()),
                    dmc::MATCH_WASTE => {
                        pop!();
                    }
                    dmc::MATCH_RETURN => ret = pop!(),
                    // `print_process_info` of `c_p` into a binary.
                    dmc::MATCH_PROCESS_DUMP => {
                        std::hint::cold_path();
                        let dump = c_p.as_mut().map(crate::natives::proc::process_dump);
                        let Some(dump) = dump else { fail!() };
                        push_esp!(TermBuilder::new(build_proc!()).binary(&dump));
                    }
                    // Debugging, not for production: `erts_printf("%T\n", esp[-1])`.
                    dmc::MATCH_DISPLAY => {
                        std::hint::cold_path();
                        crate::erl_printf::erts_printf_term_line(*top_esp!());
                        *top_esp!() = true_term;
                    }
                    dmc::MATCH_SET_RETURN_TRACE => {
                        std::hint::cold_path();
                        *return_flags |= MATCH_SET_RETURN_TRACE;
                        push_esp!(true_term);
                    }
                    dmc::MATCH_SET_EXCEPTION_TRACE => {
                        std::hint::cold_path();
                        *return_flags |= MATCH_SET_EXCEPTION_TRACE;
                        push_esp!(true_term);
                    }
                    dmc::MATCH_IS_SEQ_TRACE => {
                        std::hint::cold_path();
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        push_esp!(bool_term(crate::seq_trace::has_token(c_p.process())));
                    }
                    // `matchSetSeqToken`: `erts_seq_trace(c_p, esp[-1], esp[-2], 0)`;
                    // `matchSetSeqTokenFake`: `seq_trace_fake(c_p, esp[-1])`.
                    dmc::MATCH_SET_SEQ_TOKEN | dmc::MATCH_SET_SEQ_TOKEN_FAKE => {
                        std::hint::cold_path();
                        let item = super::raw::term_at(esp.wrapping_sub(1));
                        let value = super::raw::term_at(esp.wrapping_sub(2));
                        let Some(c_p) = c_p.as_mut() else { fail!() };
                        let t = if op == dmc::MATCH_SET_SEQ_TOKEN {
                            match c_p.process().self_pid() {
                                Some(pid) => {
                                    crate::seq_trace::erts_seq_trace(c_p, pid, (item, value), false)
                                }
                                None => Term::NON_VALUE,
                            }
                        } else {
                            seq_trace_fake(c_p, item)
                        };
                        esp = esp.wrapping_sub(1);
                        super::raw::write_term(
                            esp.wrapping_sub(1),
                            if t.is_non_value() { fail_term } else { t },
                        );
                    }
                    dmc::MATCH_GET_SEQ_TOKEN => {
                        std::hint::cold_path();
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        let token = crate::seq_trace::token_of(c_p.process());
                        push_esp!(if token == Term::NIL {
                            token
                        } else {
                            copy_object_x(token, build_proc!(), HEAP_XTRA)
                        });
                    }
                    // `matchEnableTrace`/`matchDisableTrace`: `esp[-1]` is the flag.
                    dmc::MATCH_ENABLE_TRACE | dmc::MATCH_DISABLE_TRACE => {
                        std::hint::cold_path();
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        let ok = crate::trace::match_enable_disable_trace(
                            c_p.proc_ptr(),
                            trace_session,
                            *top_esp!(),
                            None,
                            op == dmc::MATCH_ENABLE_TRACE,
                        );
                        *top_esp!() = if ok { true_term } else { fail_term };
                    }
                    // `matchEnableTrace2`/`matchDisableTrace2`: `esp[-1]` is the target and
                    // `esp[-2]` the flag.
                    dmc::MATCH_ENABLE_TRACE2 | dmc::MATCH_DISABLE_TRACE2 => {
                        std::hint::cold_path();
                        let target = super::raw::term_at(esp.wrapping_sub(1));
                        let flag = super::raw::term_at(esp.wrapping_sub(2));
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        let ok = crate::trace::match_enable_disable_trace(
                            c_p.proc_ptr(),
                            trace_session,
                            flag,
                            Some(target),
                            op == dmc::MATCH_ENABLE_TRACE2,
                        );
                        esp = esp.wrapping_sub(1);
                        super::raw::write_term(
                            esp.wrapping_sub(1),
                            if ok { true_term } else { fail_term },
                        );
                    }
                    dmc::MATCH_CALLER => {
                        std::hint::cold_path();
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        push_esp!(build_caller(build_proc!(), c_p.process()));
                    }
                    dmc::MATCH_CALLER_LINE => {
                        std::hint::cold_path();
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        push_esp!(build_caller_line(build_proc!(), c_p.process()));
                    }
                    // `matchCurrentStacktrace`: `erts_save_stacktrace` of `c_p` to `esp[-1]` frames.
                    dmc::MATCH_CURRENT_STACKTRACE => {
                        std::hint::cold_path();
                        let depth = pop!()
                            .as_small()
                            .and_then(|depth| usize::try_from(depth).ok());
                        let (Some(c_p), Some(depth)) = (c_p.as_mut(), depth) else {
                            fail!()
                        };
                        push_esp!(crate::stacktrace::match_current_stacktrace(
                            c_p,
                            &mut build_proc,
                            depth,
                            HEAP_XTRA,
                        ));
                    }
                    dmc::MATCH_SILENT => {
                        std::hint::cold_path();
                        let value = pop!();
                        if in_flags & ERTS_PAM_IGNORE_TRACE_SILENT == 0 {
                            let Some(c_p) = c_p.as_ref() else { fail!() };
                            crate::trace::match_silent(c_p.process(), trace_session, value);
                        }
                    }
                    // `matchTrace2`: `esp[-1]` disables and `esp[-2]` enables.
                    dmc::MATCH_TRACE2 | dmc::MATCH_TRACE3 => {
                        std::hint::cold_path();
                        let flags = (
                            super::raw::term_at(esp.wrapping_sub(1)),
                            super::raw::term_at(esp.wrapping_sub(2)),
                        );
                        // `matchTrace3`: `esp[-1]` is the tracee, then the flags.
                        let (flags, target, popped) = if op == dmc::MATCH_TRACE3 {
                            (
                                (flags.1, super::raw::term_at(esp.wrapping_sub(3))),
                                Some(flags.0),
                                2,
                            )
                        } else {
                            (flags, None, 1)
                        };
                        let Some(c_p) = c_p.as_ref() else { fail!() };
                        let result =
                            crate::trace::match_trace(c_p.proc_ptr(), trace_session, flags, target);
                        esp = esp.wrapping_sub(popped);
                        super::raw::write_term(
                            esp.wrapping_sub(1),
                            result.map_or(fail_term, bool_term),
                        );
                    }
                    // Match success, now build the result.
                    dmc::MATCH_CATCH => {
                        do_catch = true;
                        if copy_result && let Some(c_p) = c_p.as_ref() {
                            build_proc = crate::CP::bif_p(c_p.as_ptr().cast());
                            if let Some(esdp) = esdp {
                                esdp.set_current_process(Some(c_p.proc_ptr()));
                            }
                        }
                    }
                    dmc::MATCH_HALT => break 'exec true,
                    _ => unreachable!("opcode {op} in a match program"),
                }
                pc = pc.wrapping_add(1);
            };
            if success {
                break ret;
            }
            *return_flags = 0;
            if fail_label >= 0 {
                // We failed during a "TryMeElse": restart with the next match program, after
                // `cleanup_match_pseudo_process(mpsp, true)`.
                pc = text.wrapping_add(fail_label as usize);
                let mut pseudo_process = crate::CP::bif_p(psp.task_ptr().cast());
                let heap = pseudo_process.heap_mut();
                if heap.has_mbuf_or_off_heap() {
                    heap.erts_cleanup_empty_process();
                }
                continue 'restart;
            }
            break Term::NON_VALUE;
        };
        if let Some(esdp) = esdp {
            esdp.set_current_process(current_scheduled);
        }
        outcome
    }
}
