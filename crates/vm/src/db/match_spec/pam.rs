//! Match program interpreter.
//!
//! Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.

use super::dmc;
use super::raw::ErtsMatchPseudoProcess;
use super::{bool_term, float_bits, is_float_term};
use super::{cons, tuple_view};
use crate::db::{EtsError, StoredTerm};
use arinsal_term::{ProcessHeap, Term, TermBuilder, TermKind, copy_term, exact_eq};

/// `am_EXIT`, the result of a failed guard BIF under `catch`. `EXIT_2` is the atom `EXIT`;
/// the generated `EXIT` is `exit`.
const fn exit_atom() -> Term {
    Term::atom(arinsal_term::atoms::EXIT_2)
}

/// `dpm_array_to_list`.
fn array_to_list(array: &[Term], heap: &mut ProcessHeap) -> Result<Term, EtsError> {
    Ok(TermBuilder::new(heap).list_from_slice(array))
}

/// Result of a successful run.
pub(super) struct Outcome {
    pub value: Term,
    /// `*return_flags`: `MATCH_SET_RETURN_TRACE` / `MATCH_SET_EXCEPTION_TRACE` bits.
    pub return_flags: u32,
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
    match tuple_view(result) {
        Some(tuple) if tuple.len() == 2 => tuple.get(1).expect("element 2"),
        _ => result,
    }
}

/// `ERTS_PAM_TMP_RESULT`: the result is consumed before the pseudo process is cleaned up.
// Port of erts/emulator/beam/global.h (enum erts_pam_run_flags), OTP-29.1.1.
pub(crate) const ERTS_PAM_TMP_RESULT: u32 = 1;
/// `ERTS_PAM_COPY_RESULT`: the body builds its result on `c_p`.
pub(crate) const ERTS_PAM_COPY_RESULT: u32 = 2;
/// `ERTS_PAM_IGNORE_TRACE_SILENT`: `{silent, _}` changes nothing (`erlang:match_spec_test/3`).
pub(crate) const ERTS_PAM_IGNORE_TRACE_SILENT: u32 = 4;

/// Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.
///
/// The guard BIFs run with `c_p = psp`, the pseudo process, which `esdp->current_process` names
/// for the run (:2256, :3138). After `matchCatch` under `ERTS_PAM_COPY_RESULT` the program
/// builds on `c_p` (`build_proc = c_p`, :3100) and `esdp->current_process` is `c_p`.
///
/// `term` is the object for table programs; `array` holds the call arguments for trace
/// programs. `dbterm` is the stored object `term` is the tuple of (`ERTS_PAM_CONTIGUOUS_TUPLE`
/// of `db_match_dbterm_uncompressed`). Returns `None` when no clause matched
/// (`THE_NON_VALUE`).
#[allow(clippy::too_many_arguments)] // The arguments of erts db_prog_match.
#[inline(always)]
pub(super) fn db_prog_match(
    c_p: Option<&mut crate::CP<'_>>,
    self_: Term,
    program: *const u64,
    mpsp: &mut ErtsMatchPseudoProcess,
    (num_bindings, trace_session): (usize, u64),
    (term, dbterm): (Term, Option<&StoredTerm>),
    array: &[Term],
    in_flags: u32,
) -> Result<Option<Outcome>, EtsError> {
    debug_assert!(c_p.is_some() || in_flags & ERTS_PAM_COPY_RESULT == 0);
    let esdp = crate::sched_data_key::erts_get_scheduler_data_ref();
    let current_scheduled = esdp.and_then(crate::ErtsSchedulerData::current_process);
    let psp = mpsp.proc_ptr();
    let outcome = run_program(
        (c_p, self_),
        (esdp, psp),
        program,
        mpsp,
        (num_bindings, trace_session),
        (term, dbterm),
        array,
        in_flags,
    );
    // `if (esdp) esdp->current_process = current_scheduled;`
    if let Some(esdp) = esdp {
        esdp.set_current_process(current_scheduled);
    }
    outcome
}

/// The instruction loop of [`db_prog_match`], apart so that the error returns of the Rust
/// operations leave `esdp->current_process` to the caller to restore.
#[allow(clippy::too_many_arguments)] // The arguments of erts db_prog_match.
#[inline(always)]
fn run_program(
    (mut c_p, self_): (Option<&mut crate::CP<'_>>, Term),
    (esdp, psp): (
        Option<&crate::ErtsSchedulerData>,
        crate::erl_process::ProcPtr,
    ),
    program: *const u64,
    mpsp: &mut ErtsMatchPseudoProcess,
    (num_bindings, trace_session): (usize, u64),
    (term, dbterm): (Term, Option<&StoredTerm>),
    array: &[Term],
    in_flags: u32,
) -> Result<Option<Outcome>, EtsError> {
    let arity = array.len();
    let copy_result = in_flags & ERTS_PAM_COPY_RESULT != 0;
    let (heap, mut variables, stack_base) = mpsp.parts(num_bindings);
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match): the pseudo-process retains
    // its variable and stack arrays across objects, and matchBind initializes each binding.
    let true_term = bool_term(true);
    let false_term = bool_term(false);
    let fail_term = exit_atom();
    let mut start = 0;
    'restart: loop {
        let mut pc = program.wrapping_add(start);
        let term_root = term;
        let mut ep = std::ptr::from_ref(&term_root).cast::<u64>();
        let mut esp = stack_base;
        let mut sp = stack_base.cast::<*const u64>();
        let mut ret = true_term;
        let mut return_flags = 0u32;
        let mut do_catch = false;
        let mut fail_label = -1_isize;
        let mut build_on_c_p = false;
        // `esdp->current_process = psp;`
        if let Some(esdp) = esdp {
            esdp.set_current_process(Some(psp));
        }
        // `FAIL()`: leave the instruction loop with `false`.
        let success = 'exec: loop {
            let op = super::raw::word_at(pc);
            pc = pc.wrapping_add(1);
            macro_rules! fail {
                () => {
                    break 'exec false
                };
            }
            macro_rules! operand {
                () => {{
                    let word = super::raw::word_at(pc);
                    pc = pc.wrapping_add(1);
                    word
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
                    match c_p.as_deref_mut() {
                        Some(c_p) if build_on_c_p => c_p.heap_mut(),
                        _ => &mut *heap,
                    }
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
                dmc::MATCH_TRY_ME_ELSE => fail_label = operand!() as isize,
                dmc::MATCH_ARRAY => {
                    let n = operand!() as usize;
                    // Only when tracing: always the first instruction.
                    if n != arity {
                        fail!();
                    }
                    ep = array.as_ptr().cast::<u64>();
                }
                dmc::MATCH_ARRAY_PREFIX => {
                    let n = operand!() as usize;
                    if n > arity {
                        fail!();
                    }
                    ep = array.as_ptr().cast::<u64>();
                }
                dmc::MATCH_ARRAY_BIND => {
                    let n = operand!() as usize;
                    variables.write(n, array_to_list(array, build_proc!())?)
                }
                dmc::MATCH_TUPLE => {
                    let n = operand!() as usize;
                    let value = deref!();
                    match tuple_view(value) {
                        Some(view) if view.len() == n => ep = view.words().as_ptr(),
                        _ => fail!(),
                    }
                }
                dmc::MATCH_PUSH_T => {
                    let n = operand!() as usize;
                    let value = deref!();
                    match tuple_view(value) {
                        Some(view) if view.len() == n => {
                            push_sp!(view.words().as_ptr());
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
                        || arinsal_maps::size(value).map_err(|_| EtsError::BadArg)? < n
                    {
                        fail!();
                    }
                    ep = (value.word() & !7) as *const u64;
                }
                dmc::MATCH_PUSH_M => {
                    let n = operand!() as usize;
                    let value = deref!();
                    if value.classify() != TermKind::Map
                        || arinsal_maps::size(value).map_err(|_| EtsError::BadArg)? < n
                    {
                        fail!();
                    }
                    push_sp!((value.word() & !7) as *const u64);
                    ep = ep.wrapping_add(1);
                }
                dmc::MATCH_KEY => {
                    let key = super::raw::term(operand!());
                    let map = super::raw::boxed_term(ep);
                    match arinsal_maps::get_ptr(map, key).map_err(|_| EtsError::BadArg)? {
                        Some(value) => {
                            push_sp!(ep);
                            ep = value;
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
                dmc::MATCH_EQ_REF | dmc::MATCH_EQ_BIG => {
                    let header = super::raw::word_at(pc);
                    let words = arinsal_term::raw::boxed_object_word_count(header)
                        .expect("compiled match literal has a valid boxed header");
                    let value = deref!();
                    let kind_matches = if op == dmc::MATCH_EQ_REF {
                        value.classify() == TermKind::Ref
                    } else {
                        value.classify() == TermKind::Number && !is_float_term(value)
                    };
                    if !kind_matches || !super::raw::boxed_words_equal(value, pc, words) {
                        fail!();
                    }
                    pc = pc.wrapping_add(words);
                    ep = ep.wrapping_add(1);
                }
                dmc::MATCH_EQ_FLOAT => {
                    let bits = operand!();
                    let value = deref!();
                    if !is_float_term(value) || float_bits(value)? != bits {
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
                    *head = TermBuilder::new(build_proc!()).cons(*head, tail);
                }
                dmc::MATCH_CONS_B => {
                    let head = pop!();
                    let tail = top_esp!();
                    *tail = TermBuilder::new(build_proc!()).cons(head, *tail);
                }
                dmc::MATCH_MK_TUPLE => {
                    let n = operand!() as usize;
                    let base_esp = esp.wrapping_sub(n);
                    super::raw::reverse_terms(base_esp, n);
                    let tuple =
                        TermBuilder::new(build_proc!()).tuple(super::raw::terms(base_esp, n))?;
                    esp = base_esp;
                    push_esp!(tuple);
                }
                dmc::MATCH_MK_FLATMAP => {
                    let n = operand!() as usize;
                    let keys_term = pop!();
                    let Some(keys) = tuple_view(keys_term) else {
                        fail!()
                    };
                    let base_esp = esp.wrapping_sub(n);
                    super::raw::reverse_terms(base_esp, n);
                    for index in 0..n {
                        if keys.get(index).is_none() {
                            fail!();
                        }
                    }
                    let map = TermBuilder::new(build_proc!())
                        .flatmap_with_key_tuple_usort(keys_term, super::raw::terms(base_esp, n))?;
                    esp = base_esp;
                    push_esp!(map);
                }
                dmc::MATCH_MK_HASHMAP => {
                    let n = operand!() as usize;
                    let base_esp = esp.wrapping_sub(2 * n);
                    let pairs: Vec<(Term, Term)> = super::raw::terms(base_esp, 2 * n)
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|[key, value]| (*key, *value))
                        .collect();
                    esp = base_esp;
                    let mut random =
                        || arinsal_erts_process::sched_random::erts_sched_local_random(0);
                    push_esp!(
                        TermBuilder::new(build_proc!())
                            .flatmap_from_pairs_with_random(&pairs, &mut random)?
                    );
                }
                dmc::MATCH_CALL0 => {
                    let bif = super::raw::guard_entry(operand!());
                    let mut bif_args = [0u64; 3];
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
                        esp.wrapping_sub(1)
                    ));
                    *top_esp!() = value;
                }
                dmc::MATCH_CALL2 => {
                    let bif = super::raw::guard_entry(operand!());
                    let mut bif_args = [
                        super::raw::bif_arg_at(esp.wrapping_sub(1)).word(),
                        super::raw::bif_arg_at(esp.wrapping_sub(2)).word(),
                        0,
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
                        super::raw::bif_arg_at(esp.wrapping_sub(1)).word(),
                        super::raw::bif_arg_at(esp.wrapping_sub(2)).word(),
                        super::raw::bif_arg_at(esp.wrapping_sub(3)).word(),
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
                        // Build copy on callers heap.
                        variables.write(n, copy_term(variables.read(n), build_proc!()));
                    }
                    push_esp!(variables.read(n));
                }
                dmc::MATCH_PUSH_V => {
                    let n = operand!() as usize;
                    push_esp!(variables.read(n));
                }
                dmc::MATCH_PUSH_EXPR => {
                    if copy_result {
                        push_esp!(match dbterm {
                            Some(stored) => stored.copy_uncompressed(build_proc!()),
                            None => copy_term(term, build_proc!()),
                        });
                    } else {
                        push_esp!(term);
                    }
                }
                dmc::MATCH_PUSH_ARRAY_AS_LIST | dmc::MATCH_PUSH_ARRAY_AS_LIST_U => {
                    push_esp!(array_to_list(array, build_proc!())?);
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
                dmc::MATCH_SELF => push_esp!(self_),
                dmc::MATCH_WASTE => {
                    pop!();
                }
                dmc::MATCH_RETURN => ret = pop!(),
                // `print_process_info` of `c_p` into a binary.
                dmc::MATCH_PROCESS_DUMP => {
                    let dump = c_p.as_deref_mut().map(crate::natives::proc::process_dump);
                    let Some(dump) = dump else { fail!() };
                    push_esp!(TermBuilder::new(build_proc!()).binary(&dump));
                }
                // Debugging, not for production: `erts_printf("%T\n", esp[-1])`.
                dmc::MATCH_DISPLAY => {
                    crate::erl_printf::erts_printf_term_line(*top_esp!());
                    *top_esp!() = true_term;
                }
                dmc::MATCH_SET_RETURN_TRACE => {
                    return_flags |= MATCH_SET_RETURN_TRACE;
                    push_esp!(true_term);
                }
                dmc::MATCH_SET_EXCEPTION_TRACE => {
                    return_flags |= MATCH_SET_EXCEPTION_TRACE;
                    push_esp!(true_term);
                }
                dmc::MATCH_IS_SEQ_TRACE => match c_p.as_deref() {
                    Some(c_p) => push_esp!(bool_term(crate::seq_trace::has_token(c_p.process()))),
                    None => fail!(),
                },
                // `matchSetSeqToken`: `erts_seq_trace(c_p, esp[-1], esp[-2], 0)`;
                // `matchSetSeqTokenFake`: `seq_trace_fake(c_p, esp[-1])`.
                dmc::MATCH_SET_SEQ_TOKEN | dmc::MATCH_SET_SEQ_TOKEN_FAKE => {
                    let item = super::raw::term_at(esp.wrapping_sub(1));
                    let value = super::raw::term_at(esp.wrapping_sub(2));
                    let Some(c_p) = c_p.as_deref_mut() else {
                        fail!()
                    };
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
                dmc::MATCH_GET_SEQ_TOKEN => match c_p
                    .as_deref()
                    .map(|c_p| crate::seq_trace::token_of(c_p.process()))
                {
                    Some(token) if token == Term::NIL => push_esp!(Term::NIL),
                    Some(token) => push_esp!(copy_term(token, build_proc!())),
                    None => fail!(),
                },
                // `matchEnableTrace`/`matchDisableTrace`: `esp[-1]` is the flag.
                dmc::MATCH_ENABLE_TRACE | dmc::MATCH_DISABLE_TRACE => {
                    let Some(c_p) = c_p.as_deref() else { fail!() };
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
                    let target = super::raw::term_at(esp.wrapping_sub(1));
                    let flag = super::raw::term_at(esp.wrapping_sub(2));
                    let Some(c_p) = c_p.as_deref() else { fail!() };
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
                // `matchCaller`: `{M, F, A}` of the return address at `c_p->stop[0]`.
                dmc::MATCH_CALLER => {
                    let Some(c_p) = c_p.as_deref() else { fail!() };
                    match crate::trace::match_caller(c_p.process()) {
                        None => push_esp!(Term::atom(arinsal_term::atoms::UNDEFINED)),
                        Some(caller) => push_esp!(TermBuilder::new(build_proc!()).tuple3(
                            caller.module,
                            caller.function,
                            caller.arity
                        )),
                    }
                }
                // `matchCallerLine`: `{M, F, A, {File, Line} | undefined}`.
                dmc::MATCH_CALLER_LINE => {
                    let Some(c_p) = c_p.as_deref() else { fail!() };
                    match crate::trace::match_caller(c_p.process()) {
                        None => push_esp!(Term::atom(arinsal_term::atoms::UNDEFINED)),
                        Some(caller) => {
                            let mut builder = TermBuilder::new(build_proc!());
                            let location = match caller.location {
                                None => Term::atom(arinsal_term::atoms::UNDEFINED),
                                Some((file, line)) => builder.tuple2(file, line),
                            };
                            push_esp!(builder.tuple4(
                                caller.module,
                                caller.function,
                                caller.arity,
                                location
                            ))
                        }
                    }
                }
                // `matchCurrentStacktrace`: `erts_save_stacktrace` of `c_p` to `esp[-1]` frames.
                dmc::MATCH_CURRENT_STACKTRACE => {
                    let depth = pop!()
                        .as_small()
                        .and_then(|depth| usize::try_from(depth).ok());
                    let (Some(c_p), Some(depth)) = (c_p.as_deref_mut(), depth) else {
                        fail!()
                    };
                    let trace = crate::stacktrace::build(c_p, depth);
                    push_esp!(if build_on_c_p {
                        trace
                    } else {
                        copy_term(trace, &mut *heap)
                    });
                }
                dmc::MATCH_SILENT => {
                    let value = pop!();
                    if in_flags & ERTS_PAM_IGNORE_TRACE_SILENT == 0 {
                        let Some(c_p) = c_p.as_deref() else { fail!() };
                        crate::trace::match_silent(c_p.process(), trace_session, value);
                    }
                }
                // `matchTrace2`: `esp[-1]` disables and `esp[-2]` enables.
                dmc::MATCH_TRACE2 | dmc::MATCH_TRACE3 => {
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
                    let Some(c_p) = c_p.as_deref() else { fail!() };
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
                    if copy_result && let Some(c_p) = c_p.as_deref() {
                        build_on_c_p = true;
                        if let Some(esdp) = esdp {
                            esdp.set_current_process(Some(c_p.proc_ptr()));
                        }
                    }
                }
                dmc::MATCH_HALT => break 'exec true,
                _ => fail!(),
            }
        };
        if success {
            return Ok(Some(Outcome {
                value: ret,
                return_flags,
            }));
        }
        if fail_label >= 0 {
            // We failed during a "TryMeElse": restart with the next match program, after
            // `cleanup_match_pseudo_process(mpsp, true)`.
            if heap.has_mbuf_or_off_heap() {
                heap.erts_cleanup_empty_process();
            }
            start = fail_label as usize;
            continue 'restart;
        }
        return Ok(None);
    }
}
