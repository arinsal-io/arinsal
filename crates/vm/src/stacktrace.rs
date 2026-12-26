//! Symbolic stack traces from BEAM continuations.
//!
//! Port of erts/emulator/beam/beam_common.c (`save_stacktrace`, `gather_stacktrace`,
//! `build_stacktrace`, `expand_error_value`) and error.h (`struct StackTrace`), OTP-29.1.1.

use crate::Process;
use arinsal_term::exc::Class;
use arinsal_term::raw::{Uninit, set_stacktrace_freason, with_bignum_digits};
use arinsal_term::{Atom, ErtsCodeMfa, HeapAlloc, HeapFactory, Term, TermKind, atoms};

/// `struct StackTrace` words after the bignum header: `freason`, `pc`, `current`, and `depth`
/// with `max_depth` sharing one word (two C `int`s), as in erts/emulator/beam/error.h:222-230.
const STACKTRACE_HEADER_WORDS: usize = 4;

/// `(depth, max_depth)` of a `StackTrace` depth word.
fn stacktrace_depths(word: u64) -> (usize, usize) {
    ((word as u32) as usize, (word >> 32) as usize)
}

/// The first `arity` argument registers as a list on the process heap (HAlloc: young heap,
/// else a heap fragment; never fails).
// Port of erts/emulator/beam/beam_common.c:1186 (make_arglist), OTP-29.1.1.
pub(crate) fn make_arglist(p: &mut crate::CP<'_>, registers: *const u64, arity: usize) -> Term {
    let mut hp = p.heap_mut().halloc(arity * 2);
    let mut args = Term::NIL;
    for index in (0..arity).rev() {
        let value = crate::raw::beam_common_ffi::read_term(registers.cast(), index);
        args = hp.take(2).cons_at(value, args);
    }
    args
}

/// The return addresses on the stack of `p`, as long as `trace` has room for them.
///
/// This is a scan: each CP on the stack is taken for the start of a frame. That is so for a stack
/// as the program left it, and asserted. While a match specification of a call trace runs, it is
/// not so for the first words of the stack: `fixup_cp_before_trace` has replaced the return
/// address of the trace frame on top, its data is scanned, and the `&mfa` in it is a CP. `erl`
/// reports it as a frame of its own (a debug build of it stops at the assertion). `frames_from`
/// is the address from which on each CP starts a frame.
// Port of erts/emulator/beam/beam_common.c:782-837 (gather_stacktrace), OTP-29.1.1.
fn gather_stacktrace(
    p: &Process,
    trace: crate::raw::stacktrace::StackTrace,
    frames_from: *const u64,
) {
    use crate::beam_jit_main::{
        beam_call_trace_return, beam_exception_trace, beam_return_to_trace, beam_return_trace,
    };
    use crate::trace::{
        BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ, BEAM_RETURN_TO_TRACE_FRAME_SZ,
        BEAM_RETURN_TRACE_FRAME_SZ,
    };

    let max_depth = trace.max_depth();
    let depth = trace.depth();
    if depth >= max_depth {
        debug_assert_eq!(depth, max_depth);
        return;
    }
    let mut prev = if depth > 0 {
        trace.trace(depth - 1)
    } else {
        trace.pc()
    };
    let mut ptr = p.heap.abi.stop as *const u64;
    let stack_start = p.heap.abi.hend as *const u64;
    // beamasm_init publishes these continuations before schedulers start. As in erts,
    // the frame comparisons use those same addresses for the entire walk.
    let return_trace = beam_return_trace().addr();
    let exception_trace = beam_exception_trace().addr();
    let call_trace_return = beam_call_trace_return().addr();
    let return_to_trace = beam_return_to_trace().addr();
    while ptr < stack_start && trace.depth() < max_depth {
        let word = crate::raw::beam_common_ffi::read_word(ptr, 0);
        if arinsal_term::is_cp(word) {
            if ptr >= frames_from {
                crate::raw::beam_common_ffi::debug_assert_frame(ptr);
            }
            let (return_address, frame) = crate::raw::beam_common_ffi::frame_words(ptr);
            if return_address == return_trace || return_address == exception_trace {
                ptr = frame.wrapping_add(BEAM_RETURN_TRACE_FRAME_SZ);
            } else if return_address == call_trace_return {
                ptr = frame.wrapping_add(BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ);
            } else if return_address == return_to_trace {
                ptr = frame.wrapping_add(BEAM_RETURN_TO_TRACE_FRAME_SZ);
            } else {
                if return_address != prev {
                    prev = return_address;
                    // BEAMASM return addresses point after the call. Save a PC inside it.
                    trace.push(return_address.wrapping_sub(1));
                }
                ptr = frame;
            }
        } else {
            ptr = ptr.wrapping_add(1);
        }
    }
}

/// Port of erts/emulator/beam/code_ix.h:346 (`erts_codemfa_to_code`), OTP-29.1.1.
fn erts_codemfa_to_code(mfa: *const ErtsCodeMfa) -> usize {
    mfa as usize + core::mem::size_of::<ErtsCodeMfa>()
}

fn is_function_clause(freason: u64) -> bool {
    arinsal_term::exc::exc_index(freason)
        == arinsal_term::exc::exc_index(arinsal_term::exc::EXC_FUNCTION_CLAUSE)
}

fn is_non_bif_exception(mfa: &ErtsCodeMfa) -> bool {
    if mfa.module != Term::atom(atoms::ERLANG) {
        return false;
    }
    let function = mfa.function;
    let arity = mfa.arity;
    (function == Term::atom(atoms::ERROR) && matches!(arity, 1..=3))
        || (function == Term::atom(atoms::EXIT) && arity == 1)
        || (function == Term::atom(atoms::THROW) && arity == 1)
}

// Port of erts/emulator/beam/beam_common.c:924-987 (save_stacktrace), OTP-29.1.1.
fn format_module_for(module: Term) -> Option<Atom> {
    match module.as_atom()? {
        atoms::ATOMICS
        | atoms::COUNTERS
        | atoms::ERLANG
        | atoms::ERTS_INTERNAL
        | atoms::PERSISTENT_TERM => Some(atoms::ERL_ERTS_ERRORS),
        atoms::CODE | atoms::OS => Some(atoms::ERL_KERNEL_ERRORS),
        atoms::BINARY
        | atoms::ETS
        | atoms::LISTS
        | atoms::MAPS
        | atoms::MATH
        | atoms::RE
        | atoms::UNICODE => Some(atoms::ERL_STDLIB_ERRORS),
        _ => None,
    }
}

/// Port of erts/emulator/beam/beam_common.c:880 (`save_stacktrace`), OTP-29.1.1.
///
/// Fills `c_p->ftrace` with `{StackTrace, Args, ErrorInfo}`.
pub(super) fn save_stacktrace(
    p: &mut crate::CP<'_>,
    pc: usize,
    registers: *const u64,
    bif_mfa: *const ErtsCodeMfa,
    mut args: Term,
) {
    use crate::raw::stacktrace::{STACKTRACE_TRACE_OFFSET_WORDS, StackTrace};
    use arinsal_term::exc::{EXC_ERROR_3, EXF_HAS_EXT_INFO};

    let max_depth = (crate::erl_init::erts_backtrace_depth() - 1).max(0) as usize;
    let freason = p.heap().abi.exc.freason;
    let words = STACKTRACE_TRACE_OFFSET_WORDS + max_depth;
    let saved_trace = StackTrace::initialize(p.heap_mut().halloc(words), freason, max_depth);
    let mut error_info = Term::NON_VALUE;

    let mfa = (!bif_mfa.is_null()).then(|| crate::natives::raw::code_mfa(bif_mfa));
    if let Some(mfa) = mfa.filter(|mfa| !is_non_bif_exception(mfa)) {
        saved_trace.set_current(bif_mfa);
        if max_depth > 0 {
            saved_trace.push(pc);
        }
        saved_trace.set_pc(0);
        if let Some(format_module) = format_module_for(mfa.module) {
            let cause = (freason & EXF_HAS_EXT_INFO != 0).then_some(p.heap().abi.exc.fvalue);
            error_info = crate::raw::stacktrace::format_error_info(
                p.heap_mut(),
                Term::atom(format_module),
                cause,
            );
        }
        args = make_arglist(p, registers, mfa.arity);
    } else {
        if bif_mfa.is_null() && freason & EXF_HAS_EXT_INFO != 0 {
            let value = p.heap().abi.exc.fvalue;
            if value.classify() == TermKind::Map {
                error_info = value;
            }
        }
        saved_trace.set_current(p.heap().abi.current);
        if is_function_clause(freason) {
            let current = p.heap().abi.current;
            let arity = if current.is_null() {
                0
            } else {
                crate::natives::raw::code_mfa(current).arity
            };
            args = make_arglist(p, registers, arity);
            saved_trace.set_pc(0);
        } else {
            saved_trace.set_pc(pc);
        }
    }
    if freason == EXC_ERROR_3 {
        error_info = p.heap().abi.exc.fvalue;
    }

    let package_words = 4 + if error_info.is_non_value() { 0 } else { 5 };
    let hp = p.heap_mut().halloc(package_words);
    let ftrace = crate::raw::stacktrace::package(hp, saved_trace.boxed(), args, error_info);
    p.heap_mut().abi.ftrace = ftrace;
    gather_stacktrace(p.process(), saved_trace, std::ptr::null());
}

/// The generic exit code of a class (`EXC_ERROR`, `EXC_EXIT`, `EXC_THROWN`), zero for none.
// Port of erts/emulator/beam/error.h (EXC_ERROR, EXC_EXIT, EXC_THROWN), OTP-29.1.1.
pub(crate) fn class_to_freason(class: Option<Class>) -> u64 {
    use arinsal_beamasm::exc::{EXC_ERROR, EXC_EXIT, EXC_THROWN};
    match class {
        None => 0,
        Some(Class::Error) => EXC_ERROR,
        Some(Class::Exit) => EXC_EXIT,
        Some(Class::Throw) => EXC_THROWN,
    }
}

/// Whether the saved `ftrace` tuple's `pc`, `current` or `trace[]` names `module`.
///
/// Port of erts/emulator/beam/beam_bif_load.c:1191-1213 (`check_process_code`), OTP-29.1.1.
/// `ErtsInArea` on `s->pc`, `s->current` (`ErtsCodeMFA*`) and each `trace[]` continuation.
pub(crate) fn saved_trace_names_code(term: Term, in_native: impl Fn(usize) -> bool) -> bool {
    let Some(fields) = arinsal_term::term_sequence_small(term) else {
        return false;
    };
    if fields.len() != 3 {
        return false;
    }
    with_bignum_digits(fields[0], |digits, _| digits_in_area(digits, &in_native)).unwrap_or(false)
}

fn digits_in_area(digits: &[u64], in_native: &impl Fn(usize) -> bool) -> bool {
    if digits.len() < STACKTRACE_HEADER_WORDS {
        return false;
    }
    let in_area = |word: u64| word != 0 && usize::try_from(word).is_ok_and(in_native);
    if in_area(digits[1]) || in_area(digits[2]) {
        return true;
    }
    let (depth, max_depth) = stacktrace_depths(digits[3]);
    if depth > max_depth {
        return false;
    }
    let end = STACKTRACE_HEADER_WORDS.saturating_add(depth);
    if digits.len() < end {
        return false;
    }
    digits[STACKTRACE_HEADER_WORDS..end]
        .iter()
        .any(|word| in_area(*word))
}

/// `tuple_val(exc)[1..3]` of `get_trace_from_exc`, `get_args_from_exc` and
/// `get_error_info_from_exc`: the three fields read in place, nothing copied.
// Port of erts/emulator/beam/beam_common.c:1075-1115 (get_trace_from_exc and friends),
// OTP-29.1.1.
fn ftrace_parts(term: Term) -> Option<(Term, Term, Term)> {
    let tuple = arinsal_term::raw::Tuple::try_from(term).ok()?;
    if tuple.arity() != 3 {
        return None;
    }
    Some((tuple.get(0)?, tuple.get(1)?, tuple.get(2)?))
}

/// Reads the saved exception word carried by the raw stacktrace in an exception tuple.
pub(crate) fn raw_freason(term: Term) -> Option<u64> {
    let (stack, _, _) = ftrace_parts(term)?;
    with_bignum_digits(stack, |digits, _| digits.first().copied()).flatten()
}

/// Port of erts/emulator/beam/beam_common.c:1131-1178 (`get_freason_ptr_from_exc`,
/// `raw_raise`), OTP-29.1.1: the class goes straight into `StackTrace.freason`.
pub(super) fn set_raw_class(_p: &mut crate::CP<'_>, term: Term, class: Class) {
    let code = class_to_freason(Some(class)) & !arinsal_beamasm::exc::EXF_SAVETRACE;
    if let Some((stack, _, _)) = ftrace_parts(term) {
        set_stacktrace_freason(stack, code);
    }
}

use crate::beam_ranges::{FunctionInfo, erts_lookup_function_info, erts_set_current_function};

/// Write one MFA tuple and its location at the heap cursor.
// Port of erts/emulator/beam/utils.c:3430 (`erts_build_mfa_item`), OTP-29.1.1.
pub(super) fn erts_build_mfa_item(
    fi: &FunctionInfo,
    hp: &mut Uninit<'_>,
    args: Term,
    mut location: Term,
) -> Term {
    let loc = fi.loc();
    if loc != crate::beam_ranges::LINE_INVALID_LOCATION {
        let line = Term::make_small(i64::from(crate::beam_ranges::loc_line(loc)));
        let file = fi.file();
        // The `3+2+3+2` words erts_lookup_function_info adds to `fi->needed` for a location.
        let mut lhp = hp.take(3 + 2 + 3 + 2);
        let tuple = lhp.take(3).tuple2_at(Term::atom(atoms::LINE), line);
        location = lhp.take(2).cons_at(tuple, location);
        let tuple = lhp.take(3).tuple2_at(Term::atom(atoms::FILE), file);
        location = lhp.cons_at(tuple, location);
    }
    let mfa = fi.mfa();
    let arity_or_args = if args.is_list() || args == Term::NIL {
        args
    } else {
        Term::make_small(mfa.arity as i64)
    };
    hp.take(5)
        .tuple4_at(mfa.module, mfa.function, arity_or_args, location)
}

/// Materialize a saved exception trace on the process heap.
// Port of erts/emulator/beam/beam_common.c:1205 (`build_stacktrace`), OTP-29.1.1.
pub(super) fn build_stacktrace(p: &mut crate::CP<'_>, exc: Term) -> Term {
    use crate::raw::stacktrace::{StackTrace, get_args_from_exc, get_error_info_from_exc};

    let Some(trace) = StackTrace::from_exception(exc) else {
        return Term::NIL;
    };
    if trace.is_raised() {
        return get_args_from_exc(exc);
    }
    let pc = trace.pc();
    let mut current_info = std::mem::MaybeUninit::uninit();
    let mut fi = if pc != 0 {
        erts_lookup_function_info(&mut current_info, pc, true)
    } else if is_function_clause(trace.freason()) {
        erts_lookup_function_info(
            &mut current_info,
            erts_codemfa_to_code(trace.current()),
            true,
        )
    } else {
        erts_set_current_function(&mut current_info, trace.current())
    };
    let depth = trace.depth();
    let initial;
    let args = if fi.present() {
        get_args_from_exc(exc)
    } else {
        if depth == 0 {
            initial = p.process().initial_mfa();
            fi = erts_set_current_function(&mut current_info, &initial);
        }
        Term::atom(arinsal_term::atoms::TRUE)
    };
    let error_info = get_error_info_from_exc(exc);
    let mut stk = crate::raw::tmp::TmpBuf::with_capacity(depth);
    let mut heap_size = if fi.present() { fi.needed + 2 } else { 0 };
    let frames = stk.lookup_stacktrace_functions(|index| trace.trace(index), &mut heap_size);
    let mut hp = p.heap_mut().halloc(heap_size);
    let mut res = build_stacktrace_frames(&mut hp, frames);
    if fi.present() {
        let frame = erts_build_mfa_item(fi, &mut hp, args, error_info);
        res = hp.take(2).cons_at(frame, res);
    }
    res
}

/// Port of erts/emulator/beam/erl_bif_info.c:2408 (`erts_build_stacktrace`), OTP-29.1.1.
fn erts_build_stacktrace(
    c_p: &mut crate::CP<'_>,
    max_depth: usize,
    include_i: bool,
    mut factory: Option<&mut HeapFactory>,
    reserve: Option<&mut usize>,
    mut temporary_heap: Option<&mut HeapFactory>,
) -> Term {
    let mut trace = crate::raw::tmp::TmpBuf::<u64>::with_capacity(
        crate::raw::stacktrace::STACKTRACE_TRACE_OFFSET_WORDS + max_depth,
    );
    let trace = crate::raw::stacktrace::StackTrace::initialize_temporary(&mut trace, max_depth);
    if include_i && max_depth > 0 {
        // A process scheduled out at a region's resume point has `c_p->i` there while its
        // stack holds the baseline frames: `c_p->i` is the baseline PC it stands for, as for
        // every other reader of `c_p->i`.
        let i = crate::beam_ranges::erts_tier2_code_pc(c_p.heap().abi.i.addr());
        if i != 0 {
            trace.push(i);
        }
    }
    gather_stacktrace(c_p.process(), trace, std::ptr::null());
    let depth = trace.depth();
    let mut stk = crate::raw::tmp::TmpBuf::with_capacity(depth);
    let mut heap_size = 3;
    let frames = stk.lookup_stacktrace_functions(|index| trace.trace(index), &mut heap_size);
    let mut reserve_size = reserve.as_deref().copied().unwrap_or(0) + heap_size;
    let mut result = Term::NIL;
    let args = Term::atom(arinsal_term::atoms::TRUE);
    for info in frames.iter().rev() {
        let words = info.needed + 2;
        reserve_size -= words;
        result = if let Some(factory) = factory.as_deref_mut() {
            factory.produce(c_p.heap_mut(), words, reserve_size, |block| {
                let mut hp = block.heap_alloc().halloc(words);
                let frame = erts_build_mfa_item(info, &mut hp, args, Term::NIL);
                hp.cons_at(frame, result)
            })
        } else {
            let mut hp = temporary_heap
                .as_deref_mut()
                .expect("stacktrace heap factory")
                .halloc_with_extra(words, reserve_size);
            let frame = erts_build_mfa_item(info, &mut hp, args, Term::NIL);
            hp.cons_at(frame, result)
        };
    }
    if let Some(reserve) = reserve {
        *reserve = reserve_size;
    }
    result
}

/// Write the saved continuation frames in reverse order into an HAlloc block.
// Port of erts/emulator/beam/beam_common.c:1276 (build_stacktrace), OTP-29.1.1.
fn build_stacktrace_frames(hp: &mut Uninit<'_>, frames: &[FunctionInfo]) -> Term {
    let mut result = Term::NIL;
    let args = Term::atom(arinsal_term::atoms::TRUE);
    for info in frames.iter().rev() {
        let frame = erts_build_mfa_item(info, hp, args, Term::NIL);
        result = hp.take(2).cons_at(frame, result);
    }
    result
}

/// Read the live stack from `c_p` and construct its frames on the match interpreter's heap.
// Port of erts/emulator/beam/erl_db_util.c:2945 (matchCurrentStacktrace: erts_save_stacktrace,
// then one HAllocX for all frames), OTP-29.1.1.
pub(crate) fn match_current_stacktrace(
    c_p: &mut crate::CP<'_>,
    build_proc: &mut crate::CP<'_>,
    depth: usize,
    extra: usize,
) -> Term {
    use crate::raw::stacktrace::{STACKTRACE_TRACE_OFFSET_WORDS, StackTrace};

    let mut trace =
        crate::raw::tmp::TmpBuf::<u64>::with_capacity(STACKTRACE_TRACE_OFFSET_WORDS + depth);
    let trace = StackTrace::initialize_temporary(&mut trace, depth);
    // Behind the largest trace frame that `fixup_cp_before_trace` can have changed.
    let frames_from = (c_p.heap().abi.stop as *const u64)
        .wrapping_add(arinsal_term::erts_cp_size() + crate::trace::BEAM_RETURN_TRACE_FRAME_SZ);
    gather_stacktrace(c_p.process(), trace, frames_from);
    let mut stk = crate::raw::tmp::TmpBuf::with_capacity(trace.depth());
    let mut heap_size = 0;
    let frames = stk.lookup_stacktrace_functions(|index| trace.trace(index), &mut heap_size);
    if frames.is_empty() {
        return Term::NIL;
    }
    let mut hp = build_proc.heap_mut().halloc_with_extra(heap_size, extra);
    build_stacktrace_frames(&mut hp, frames)
}

/// Build `erts_build_stacktrace` terms in the caller's temporary factory,
/// `erts_factory_tmp_init(&hfact, NULL, 0, ERTS_ALC_T_TMP)`.
// Port of erts/emulator/beam/erl_gc.c:3777 (`erts_build_stacktrace`, include_i = 1), OTP-29.1.1.
pub(super) fn build_tmp(c_p: &mut crate::CP<'_>, depth: usize) -> (HeapFactory, Term) {
    let mut heap = HeapFactory::tmp_init(
        std::ptr::null_mut(),
        0,
        arinsal_alloc::typed::ErtsAlcType::TMP,
    );
    let trace = erts_build_stacktrace(c_p, depth, true, None, None, Some(&mut heap));
    (heap, trace)
}

/// Build the live `process_info` stacktrace using `erts_build_stacktrace`'s per-frame heap
/// reservations and the caller's remaining result reserve.
pub(super) fn build_for_process_info(
    factory: &mut HeapFactory,
    c_p: &mut crate::CP<'_>,
    depth: usize,
    include_i: bool,
    reserve: &mut usize,
) -> Term {
    erts_build_stacktrace(c_p, depth, include_i, Some(factory), Some(reserve), None)
}

/// Handler address of a stack word that is a catch tag of native code.
pub(crate) fn native_catch_address(term: Term) -> Option<usize> {
    let word = term.tagged_word();
    crate::beam_catches::is_catch(word).then(|| crate::beam_catches::catch_pc(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::stacktrace::{StackTrace, package};

    #[test]
    fn erts_ftrace_uses_stacktrace_bignum_fields_and_three_tuple() {
        let freason = arinsal_beamasm::exc::EXC_ERROR;
        let mut words = [0; 11];
        let trace = StackTrace::initialize(Uninit::from(&mut words[..7]), freason, 2);
        trace.set_pc(0x1000);
        trace.set_current(std::ptr::null());
        trace.push(0x2000);
        let hp = Uninit::from(&mut words[7..]);
        let ftrace = package(hp, trace.boxed(), Term::make_small(7), Term::NON_VALUE);
        similar_asserts::assert_eq!(
            &words[1..7],
            &[freason, 0x1000, 0, 1 | (2 << 32), 0x2000, 0]
        );
        let owned = arinsal_term::to_owned(ftrace).expect("packaged stacktrace");
        let arinsal_etf::OwnedTerm::Tuple(fields) = &owned else {
            panic!("expected packaged stacktrace tuple");
        };
        similar_asserts::assert_eq!(fields.len(), 3);
        assert!(matches!(fields[0], arinsal_etf::OwnedTerm::BigInt(_)));
        similar_asserts::assert_eq!(
            fields[1],
            arinsal_term::to_owned(Term::make_small(7)).unwrap()
        );
        similar_asserts::assert_eq!(fields[2], arinsal_term::to_owned(Term::NIL).unwrap());
    }
}
