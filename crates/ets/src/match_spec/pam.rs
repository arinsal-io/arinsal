//! Match program interpreter.
//!
//! Port of erts/emulator/beam/erl_db_util.c:2172 (db_prog_match), OTP-29.1.1.

use super::dmc::{self, Fast, GuardBif};
use super::{MatchContext, MatchProgram, bool_term, boolean, builtin, float_bits, is_float_term};
use super::{cons, tuple_view};
use crate::EtsError;
use arinsal_term::{Term, TermBuilder, TermKind, VecHeap, cmp, exact_eq};
use std::cmp::Ordering;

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
}

/// `am_EXIT`, the result of a failed guard BIF under `catch`. `EXIT_2` is the atom `EXIT`;
/// the generated `EXIT` is `exit`.
const fn exit_atom() -> Term {
    Term::atom(arinsal_term::atoms::EXIT_2)
}

fn small_pair(a: Term, b: Term) -> Option<(i64, i64)> {
    Some((a.as_small()?, b.as_small()?))
}

/// Run a guard BIF found in the program's `Call0..3` instruction.
// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchCall0..matchCall3), OTP-29.1.1:
// the compiler-selected BIF entry is invoked directly.
fn call_bif<C: MatchContext>(
    bif: &GuardBif,
    args: &[Term],
    heap: &mut VecHeap,
    context: &C,
) -> Result<Term, EtsError> {
    if let Some(fast_fn) = bif.fast_fn
        && let Some(value) = fast_fn(args)
    {
        return Ok(value);
    }
    match (bif.name, bif.arity) {
        ("node", 0) => {
            return context
                .node_name()
                .ok_or(EtsError::Unsupported("node context"));
        }
        ("node", 1) => return context.node_of(args[0]).ok_or(EtsError::BadArg),
        ("get_tcw", 0) => {
            return context
                .trace_control_word()
                .ok_or(EtsError::Unsupported("trace control word"));
        }
        ("set_tcw", 1) => return context.trace_operation("set_tcw", args),
        _ => {}
    }
    builtin(bif.name, args, heap)
}

/// A guard operation selected while compiling its DMC call instruction.
pub(super) type FastBifFn = fn(&[Term]) -> Option<Term>;

/// Port of erts/emulator/beam/erl_db_util.c (`matchCall0..matchCall3`), OTP-29.1.1: DMC
/// instructions carry the selected BIF entry, so dispatch does not inspect its name per object.
pub(super) const fn fast_fn_for(fast: Fast) -> Option<FastBifFn> {
    match fast {
        Fast::Eq => Some(fast_eq),
        Fast::Ne => Some(fast_ne),
        Fast::ExactEq => Some(fast_exact_eq),
        Fast::ExactNe => Some(fast_exact_ne),
        Fast::Gt => Some(fast_gt),
        Fast::Ge => Some(fast_ge),
        Fast::Lt => Some(fast_lt),
        Fast::Le => Some(fast_le),
        Fast::Add => Some(fast_add),
        Fast::Sub => Some(fast_sub),
        Fast::Mul => Some(fast_mul),
        Fast::Div => Some(fast_div),
        Fast::Rem => Some(fast_rem),
        Fast::Band => Some(fast_band),
        Fast::Bor => Some(fast_bor),
        Fast::Bxor => Some(fast_bxor),
        Fast::IsAtom => Some(fast_is_atom),
        Fast::IsInteger => Some(fast_is_integer),
        Fast::IsTuple => Some(fast_is_tuple),
        Fast::IsList => Some(fast_is_list),
        Fast::IsNumber => Some(fast_is_number),
        Fast::Not => Some(fast_not),
        Fast::Element => Some(fast_element),
        Fast::TupleSize => Some(fast_tuple_size),
        Fast::None => None,
    }
}

#[inline(always)]
fn fast_compare(args: &[Term], predicate: impl FnOnce(Ordering) -> bool) -> Option<Term> {
    let order = match small_pair(args[0], args[1]) {
        Some((a, b)) => a.cmp(&b),
        None => cmp(args[0], args[1]),
    };
    Some(bool_term(predicate(order)))
}

macro_rules! fast_compare {
    ($name:ident, $predicate:expr) => {
        fn $name(args: &[Term]) -> Option<Term> {
            fast_compare(args, $predicate)
        }
    };
}

fast_compare!(fast_eq, |order| order == Ordering::Equal);
fast_compare!(fast_ne, |order| order != Ordering::Equal);
fast_compare!(fast_gt, |order| order == Ordering::Greater);
fast_compare!(fast_ge, |order| order != Ordering::Less);
fast_compare!(fast_lt, |order| order == Ordering::Less);
fast_compare!(fast_le, |order| order != Ordering::Greater);

fn fast_exact_eq(args: &[Term]) -> Option<Term> {
    Some(bool_term(exact_eq(args[0], args[1])))
}

fn fast_exact_ne(args: &[Term]) -> Option<Term> {
    Some(bool_term(!exact_eq(args[0], args[1])))
}

#[inline(always)]
fn fast_arith(args: &[Term], f: impl FnOnce(i64, i64) -> Option<i64>) -> Option<Term> {
    small_pair(args[0], args[1])
        .and_then(|(a, b)| f(a, b))
        .and_then(Term::small)
}

macro_rules! fast_arith {
    ($name:ident, $operation:path) => {
        fn $name(args: &[Term]) -> Option<Term> {
            fast_arith(args, $operation)
        }
    };
}

fast_arith!(fast_add, i64::checked_add);
fast_arith!(fast_sub, i64::checked_sub);
fast_arith!(fast_mul, i64::checked_mul);
fast_arith!(fast_div, i64::checked_div);
fast_arith!(fast_rem, i64::checked_rem);

fn fast_band(args: &[Term]) -> Option<Term> {
    fast_arith(args, |a, b| Some(a & b))
}

fn fast_bor(args: &[Term]) -> Option<Term> {
    fast_arith(args, |a, b| Some(a | b))
}

fn fast_bxor(args: &[Term]) -> Option<Term> {
    fast_arith(args, |a, b| Some(a ^ b))
}

fn fast_is_atom(args: &[Term]) -> Option<Term> {
    Some(bool_term(args[0].classify() == TermKind::Atom))
}

fn fast_is_integer(args: &[Term]) -> Option<Term> {
    args[0].as_small().map(|_| bool_term(true))
}

fn fast_is_tuple(args: &[Term]) -> Option<Term> {
    Some(bool_term(args[0].classify() == TermKind::Tuple))
}

fn fast_is_list(args: &[Term]) -> Option<Term> {
    Some(bool_term(matches!(
        args[0].classify(),
        TermKind::List | TermKind::Nil
    )))
}

fn fast_is_number(args: &[Term]) -> Option<Term> {
    Some(bool_term(args[0].classify() == TermKind::Number))
}

fn fast_not(args: &[Term]) -> Option<Term> {
    boolean(args[0]).map(|value| bool_term(!value))
}

fn fast_element(args: &[Term]) -> Option<Term> {
    args[0].as_small().and_then(|index| {
        let index = usize::try_from(index.checked_sub(1)?).ok()?;
        tuple_view(args[1])?.get(index)
    })
}

fn fast_tuple_size(args: &[Term]) -> Option<Term> {
    tuple_view(args[0]).and_then(|view| Term::small(view.len() as i64))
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
    prog: &MatchProgram,
    state: &mut PamState,
    term: Term,
    array: &[Term],
    context: &C,
) -> Result<Option<Outcome>, EtsError> {
    let program = prog.text.as_ptr();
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
                    let mut random = || arinsal_sched::erts_sched_local_random(0);
                    push_esp!(
                        TermBuilder::new(heap)
                            .flatmap_from_pairs_with_random(&pairs, &mut random)?
                    );
                }
                dmc::MATCH_CALL0 => {
                    match call_bif(super::raw::guard_bif(operand!()), &[], heap, context) {
                        Ok(value) => push_esp!(value),
                        Err(_) if do_catch => push_esp!(fail_term),
                        Err(_) => fail!(),
                    }
                }
                dmc::MATCH_CALL1 => {
                    let bif = super::raw::guard_bif(operand!());
                    let a = *top_esp!();
                    match call_bif(bif, &[a], heap, context) {
                        Ok(value) => *top_esp!() = value,
                        Err(_) if do_catch => *top_esp!() = fail_term,
                        Err(_) => fail!(),
                    }
                }
                dmc::MATCH_CALL2 => {
                    let bif = super::raw::guard_bif(operand!());
                    let args = [
                        super::raw::term_at(esp.wrapping_sub(1)),
                        super::raw::term_at(esp.wrapping_sub(2)),
                    ];
                    let result = call_bif(bif, &args, heap, context);
                    let value = match result {
                        Ok(value) => value,
                        Err(_) if do_catch => fail_term,
                        Err(_) => fail!(),
                    };
                    esp = esp.wrapping_sub(1);
                    super::raw::write_term(esp.wrapping_sub(1), value);
                }
                dmc::MATCH_CALL3 => {
                    let bif = super::raw::guard_bif(operand!());
                    let args = [
                        super::raw::term_at(esp.wrapping_sub(1)),
                        super::raw::term_at(esp.wrapping_sub(2)),
                        super::raw::term_at(esp.wrapping_sub(3)),
                    ];
                    let result = call_bif(bif, &args, heap, context);
                    let value = match result {
                        Ok(value) => value,
                        Err(_) if do_catch => fail_term,
                        Err(_) => fail!(),
                    };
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
