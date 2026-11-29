//! Match program interpreter.
//!
//! Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.

use super::dmc::{self, GuardBif};
use super::{MatchContext, bool_term, float_bits, is_float_term};
use super::{cons, tuple_view};
use crate::EtsError;
use arinsal_term::{Term, TermBuilder, TermKind, VecHeap, exact_eq};

/// The match pseudo process: heap, evaluation stack and variable table, reused per thread.
pub(super) struct PamState {
    pub heap: VecHeap,
    stack: Box<[u64]>,
    variables: Vec<Term>,
}

impl PamState {
    pub fn new(stack_need: usize, num_bindings: usize) -> Self {
        Self {
            // Port of erl_db_util.c:431-455 (ERTS_DEFAULT_MS_HEAP_SIZE and
            // match-pseudo-process cleanup), OTP-29.1.1.
            heap: VecHeap::with_initial_chunk_words(128),
            stack: vec![Term::NIL.word(); stack_need.max(1)].into_boxed_slice(),
            variables: vec![Term::NIL; num_bindings],
        }
    }

    /// Size the stack for another program, as `get_match_pseudo_process` does when the
    /// thread's process is reused. A state made by `new` for the program needs no call.
    pub fn prepare(&mut self, stack_need: usize, num_bindings: usize) {
        if self.stack.len() < stack_need {
            let mut stack = Vec::from(std::mem::take(&mut self.stack));
            stack.resize(stack_need, Term::NIL.word());
            self.stack = stack.into_boxed_slice();
        }
        if self.variables.len() != num_bindings {
            self.variables.resize(num_bindings, Term::NIL);
        }
    }

    // Port of erts/emulator/beam/erl_db_util.c (cleanup_match_pseudo_process), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn cleanup_match_pseudo_process(&mut self) {
        if self.heap.used_words() != 0 {
            self.heap.reset(128);
        }
    }
}

/// `am_EXIT`, the result of a failed guard BIF under `catch`. `EXIT_2` is the atom `EXIT`;
/// the generated `EXIT` is `exit`.
const fn exit_atom() -> Term {
    Term::atom(arinsal_term::atoms::EXIT_2)
}

// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchCall0, matchCall1),
// OTP-29.1.1. Process-dependent BIFs take their values from the caller's match context.
fn call_bif<C: MatchContext>(
    bif: &GuardBif,
    args: &[Term],
    heap: &mut VecHeap,
    context: &C,
) -> Term {
    match (bif.name, bif.arity) {
        ("node", 0) => context.node_name().unwrap_or(Term::NON_VALUE),
        ("node", 1) => context.node_of(args[0]).unwrap_or(Term::NON_VALUE),
        ("get_tcw", 0) => context.trace_control_word().unwrap_or(Term::NON_VALUE),
        ("set_tcw", 1) => context
            .trace_operation("set_tcw", args)
            .unwrap_or(Term::NON_VALUE),
        _ => (bif.function)(args, heap),
    }
}

/// `dpm_array_to_list`.
fn array_to_list(array: &[Term], heap: &mut VecHeap) -> Result<Term, EtsError> {
    Ok(TermBuilder::new(heap).list_from_slice(array)?)
}

/// Result of a successful run.
pub(super) struct Outcome {
    pub value: Term,
    /// A `matchReturn` ran: `{message, X}` or the table body's result.
    pub returned: bool,
}

/// Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.
///
/// `term` is the object for table programs; `array` holds the call arguments for trace
/// programs. Returns `None` when no clause matched (`THE_NON_VALUE`). Results live in
/// `state.heap`.
pub(super) fn db_prog_match<C: MatchContext>(
    program: *const u64,
    state: &mut PamState,
    term: Term,
    array: &[Term],
    context: &C,
) -> Result<Option<Outcome>, EtsError> {
    let arity = array.len();
    let PamState {
        heap,
        stack,
        variables,
    } = state;
    // Port of erts/emulator/beam/erl_db_util.c (db_prog_match): the pseudo-process retains
    // its variable and stack arrays across objects, and matchBind initializes each binding.
    let true_term = bool_term(true);
    let false_term = bool_term(false);
    let fail_term = exit_atom();
    let mut start = 0;
    let stack_base = stack.as_mut_ptr();
    'restart: loop {
        let mut pc = program.wrapping_add(start);
        let term_root = term;
        let mut ep = std::ptr::from_ref(&term_root).cast::<u64>();
        let mut esp = stack_base;
        let mut sp = stack_base.cast::<*const u64>();
        let mut ret = true_term;
        let mut returned = false;
        let mut do_catch = false;
        let mut fail_label = -1_isize;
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
                    variables[n] = array_to_list(array, heap)?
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
                    variables[n] = deref!();
                    ep = ep.wrapping_add(1);
                }
                dmc::MATCH_CMP => {
                    let n = operand!() as usize;
                    if !exact_eq(variables[n], deref!()) {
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
                dmc::MATCH_PUSH_C => push_esp!(super::raw::term(operand!())),
                dmc::MATCH_CONS_A => {
                    let tail = pop!();
                    let head = top_esp!();
                    *head = TermBuilder::new(heap).cons(*head, tail);
                }
                dmc::MATCH_CONS_B => {
                    let head = pop!();
                    let tail = top_esp!();
                    *tail = TermBuilder::new(heap).cons(head, *tail);
                }
                dmc::MATCH_MK_TUPLE => {
                    let n = operand!() as usize;
                    let base_esp = esp.wrapping_sub(n);
                    super::raw::reverse_terms(base_esp, n);
                    let tuple = TermBuilder::new(heap).tuple(super::raw::terms(base_esp, n))?;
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
                    let map = TermBuilder::new(heap)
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
                        TermBuilder::new(heap)
                            .flatmap_from_pairs_with_random(&pairs, &mut random)?
                    );
                }
                dmc::MATCH_CALL0 => {
                    let bif = super::raw::guard_bif(operand!());
                    let value = bif_result!(call_bif(bif, &[], heap, context));
                    push_esp!(value);
                }
                dmc::MATCH_CALL1 => {
                    let bif = super::raw::guard_bif(operand!());
                    let a = *top_esp!();
                    let value = bif_result!(call_bif(bif, &[a], heap, context));
                    *top_esp!() = value;
                }
                dmc::MATCH_CALL2 => {
                    let bif = super::raw::guard_entry(operand!());
                    let args = [
                        super::raw::bif_arg_at(esp.wrapping_sub(1)),
                        super::raw::bif_arg_at(esp.wrapping_sub(2)),
                    ];
                    let value = bif_result!(bif(&args, heap));
                    esp = esp.wrapping_sub(1);
                    super::raw::write_term(esp.wrapping_sub(1), value);
                }
                dmc::MATCH_CALL3 => {
                    let bif = super::raw::guard_entry(operand!());
                    let args = [
                        super::raw::bif_arg_at(esp.wrapping_sub(1)),
                        super::raw::bif_arg_at(esp.wrapping_sub(2)),
                        super::raw::bif_arg_at(esp.wrapping_sub(3)),
                    ];
                    let value = bif_result!(bif(&args, heap));
                    esp = esp.wrapping_sub(2);
                    super::raw::write_term(esp.wrapping_sub(1), value);
                }
                // Results are copied to the caller's heap when the run ends, so both variants
                // of matchPushV(Result) read the variable.
                dmc::MATCH_PUSH_V_RESULT | dmc::MATCH_PUSH_V => {
                    let n = operand!() as usize;
                    push_esp!(variables[n]);
                }
                dmc::MATCH_PUSH_EXPR => push_esp!(term),
                dmc::MATCH_PUSH_ARRAY_AS_LIST | dmc::MATCH_PUSH_ARRAY_AS_LIST_U => {
                    push_esp!(array_to_list(array, heap)?);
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
                dmc::MATCH_SELF => match context.self_pid() {
                    Some(pid) => push_esp!(pid),
                    None => fail!(),
                },
                dmc::MATCH_WASTE => {
                    pop!();
                }
                dmc::MATCH_RETURN => {
                    ret = pop!();
                    returned = true;
                }
                dmc::MATCH_PROCESS_DUMP => match context.trace_operation("process_dump", &[]) {
                    Ok(value) => push_esp!(value),
                    Err(_) => fail!(),
                },
                dmc::MATCH_DISPLAY => {
                    let value = *top_esp!();
                    match context.trace_operation("display", &[value]) {
                        Ok(result) => *top_esp!() = result,
                        Err(_) => fail!(),
                    }
                }
                dmc::MATCH_SET_RETURN_TRACE => match context.trace_operation("return_trace", &[]) {
                    Ok(value) => push_esp!(value),
                    Err(_) => fail!(),
                },
                dmc::MATCH_SET_EXCEPTION_TRACE => {
                    match context.trace_operation("exception_trace", &[]) {
                        Ok(value) => push_esp!(value),
                        Err(_) => fail!(),
                    }
                }
                dmc::MATCH_IS_SEQ_TRACE => match context.trace_operation("is_seq_trace", &[]) {
                    Ok(value) => push_esp!(value),
                    Err(_) => fail!(),
                },
                // Both read the token through the context; the fake one is the test dialect's.
                dmc::MATCH_SET_SEQ_TOKEN | dmc::MATCH_SET_SEQ_TOKEN_FAKE => {
                    let args = [
                        super::raw::term_at(esp.wrapping_sub(1)),
                        super::raw::term_at(esp.wrapping_sub(2)),
                    ];
                    esp = esp.wrapping_sub(1);
                    super::raw::write_term(
                        esp.wrapping_sub(1),
                        context
                            .trace_operation("set_seq_token", &args)
                            .unwrap_or(fail_term),
                    );
                }
                dmc::MATCH_GET_SEQ_TOKEN => match context.trace_operation("get_seq_token", &[]) {
                    Ok(value) => push_esp!(value),
                    Err(_) => fail!(),
                },
                dmc::MATCH_ENABLE_TRACE | dmc::MATCH_DISABLE_TRACE => {
                    let name = if op == dmc::MATCH_ENABLE_TRACE {
                        "enable_trace"
                    } else {
                        "disable_trace"
                    };
                    let flag = *top_esp!();
                    *top_esp!() = context.trace_operation(name, &[flag]).unwrap_or(fail_term);
                }
                dmc::MATCH_ENABLE_TRACE2 | dmc::MATCH_DISABLE_TRACE2 => {
                    let name = if op == dmc::MATCH_ENABLE_TRACE2 {
                        "enable_trace"
                    } else {
                        "disable_trace"
                    };
                    let args = [
                        super::raw::term_at(esp.wrapping_sub(1)),
                        super::raw::term_at(esp.wrapping_sub(2)),
                    ];
                    esp = esp.wrapping_sub(1);
                    super::raw::write_term(
                        esp.wrapping_sub(1),
                        context.trace_operation(name, &args).unwrap_or(fail_term),
                    );
                }
                dmc::MATCH_CALLER => match context.trace_operation("caller", &[]) {
                    Ok(value) => push_esp!(value),
                    Err(_) => fail!(),
                },
                dmc::MATCH_CALLER_LINE => match context.trace_operation("caller_line", &[]) {
                    Ok(value) => push_esp!(value),
                    Err(_) => fail!(),
                },
                dmc::MATCH_CURRENT_STACKTRACE => {
                    let depth = pop!();
                    match context.trace_operation("current_stacktrace", &[depth]) {
                        Ok(value) => push_esp!(value),
                        Err(_) => fail!(),
                    }
                }
                dmc::MATCH_SILENT => {
                    let value = pop!();
                    let _ = context.trace_operation("silent", &[value]);
                }
                dmc::MATCH_TRACE2 => {
                    let args = [
                        super::raw::term_at(esp.wrapping_sub(1)),
                        super::raw::term_at(esp.wrapping_sub(2)),
                    ];
                    esp = esp.wrapping_sub(1);
                    super::raw::write_term(
                        esp.wrapping_sub(1),
                        context.trace_operation("trace", &args).unwrap_or(fail_term),
                    );
                }
                dmc::MATCH_TRACE3 => {
                    let args = [
                        super::raw::term_at(esp.wrapping_sub(1)),
                        super::raw::term_at(esp.wrapping_sub(2)),
                        super::raw::term_at(esp.wrapping_sub(3)),
                    ];
                    esp = esp.wrapping_sub(2);
                    super::raw::write_term(
                        esp.wrapping_sub(1),
                        context.trace_operation("trace", &args).unwrap_or(fail_term),
                    );
                }
                // Match success, now build the result.
                dmc::MATCH_CATCH => do_catch = true,
                dmc::MATCH_HALT => break 'exec true,
                _ => fail!(),
            }
        };
        if success {
            return Ok(Some(Outcome {
                value: ret,
                returned,
            }));
        }
        if fail_label >= 0 {
            // We failed during a "TryMeElse": restart with the next match program.
            start = fail_label as usize;
            continue 'restart;
        }
        return Ok(None);
    }
}
