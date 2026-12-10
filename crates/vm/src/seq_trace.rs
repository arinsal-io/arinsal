//! Port of erts/emulator/beam/erl_trace.c and erl_bif_trace.c sequential tracing state.
//!
//! `SEQ_TRACE_TOKEN(p)` is a term on the process heap: `NIL`, or the five-tuple
//! `{Flags, Label, Serial, From, LastCnt}` (erl_process.h SEQ_TRACE_T_*). Messages carry their
//! own copy in `ERL_MESSAGE_TOKEN`.

use crate::Pid;
use crate::Process;
use crate::natives::bif::erts_bif_prep_error;
use crate::trace::ErtsTracer;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::Tuple;
use arinsal_term::{ProcessHeapHandle, TemporaryHeapFactory, Term, TermBuilder, atoms, exc};
use std::mem::MaybeUninit;

/// `SEQ_TRACE_SEND`, `SEQ_TRACE_RECEIVE` and `SEQ_TRACE_PRINT`: a token flag and the `type` of
/// [`seq_trace_output`].
pub(crate) const SEND: u64 = 1;
pub(crate) const RECEIVE: u64 = 2;
const PRINT: u64 = 4;
const TIMESTAMP: u64 = 8;
// Port of erts/emulator/beam/erl_process.h:1820-1830 (SEQ_TRACE_* flags), OTP-29.1.1.
const STRICT_MONOTONIC: u64 = 16;
const MONOTONIC: u64 = 32;

// Port of erts/emulator/beam/erl_process.h (SEQ_TRACE_T_FLAGS .. SEQ_TRACE_T_LASTCNT),
// OTP-29.1.1: zero-based element indices of the token tuple.
const T_FLAGS: usize = 0;
const T_LABEL: usize = 1;
const T_SERIAL: usize = 2;
const T_SENDER: usize = 3;
const T_LASTCNT: usize = 4;
const T_ARITY: usize = 5;

/// The token tuple's view (`tuple_val(token)`).
#[inline(always)]
fn t_tuple(token: Term) -> Tuple<'static> {
    Tuple::try_from(token)
        .ok()
        .filter(|tuple| tuple.arity() == T_ARITY)
        .expect("a seq_trace token is a five-tuple")
}

/// `SEQ_TRACE_T_*(token)`.
#[inline(always)]
fn t_elem(token: Term, index: usize) -> Term {
    t_tuple(token).get(index).expect("token element")
}

/// `unsigned_val(SEQ_TRACE_T_*(token))` of a small element.
#[inline(always)]
fn t_unsigned(token: Term, index: usize) -> u64 {
    t_elem(token, index)
        .as_small()
        .expect("a token counter is a small") as u64
}

fn t_flags(token: Term) -> u64 {
    t_unsigned(token, T_FLAGS)
}

fn make_small(value: u64) -> Term {
    Term::small(value as i64).expect("a seq_trace counter is a small")
}

/// `is_tuple(token) && arityval == 5` with small flags, serial and lastcnt: the shape a `*_TT`
/// control message must carry.
// Port of erts/emulator/beam/dist.c (erts_net_message: the token of the *_TT operations),
// OTP-29.1.1.
pub(crate) fn is_token(token: Term) -> bool {
    Tuple::try_from(token).ok().is_some_and(|tuple| {
        tuple.arity() == 5
            && [T_FLAGS, T_SERIAL, T_LASTCNT].into_iter().all(|index| {
                tuple
                    .get(index)
                    .and_then(Term::as_small)
                    .is_some_and(|value| value >= 0)
            })
    })
}

/// `SEQ_TRACE_T_SERIAL(token)`: the element itself, a tagged small.
pub(crate) fn token_serial(token: Term) -> Term {
    t_elem(token, T_SERIAL)
}

/// `have_seqtrace(SEQ_TRACE_TOKEN(p))`.
#[inline(always)]
pub(crate) fn has_token(process: &Process) -> bool {
    process.heap.abi.seq_trace_token != Term::NIL
}

/// `SEQ_TRACE_TOKEN(p)`: `NIL` or the token tuple on the process heap.
#[inline(always)]
pub(crate) fn token_of(process: &Process) -> Term {
    process.heap.abi.seq_trace_token
}

/// `seq_trace_update_serial(p)`: the token's sender, serial and lastcnt are written in place.
// Port of erts/emulator/beam/erl_trace.c:918-940 (seq_trace_update_serial), OTP-29.1.1.
pub(crate) fn update_serial(c_p: *mut Process) {
    let pid = {
        let p = &mut crate::CP::bif_p(c_p.cast());
        if !has_token(p.process()) {
            return;
        }
        crate::native_hooks::from_raw(
            p.heap()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    };
    let tracer = crate::erl_trace::erts_get_system_seq_tracer();
    if tracer != Term::NIL && !wants_seq_trace(tracer, pid) {
        return;
    }
    let p = &mut crate::CP::bif_p(c_p.cast());
    let token = t_tuple(token_of(p.process()));
    token.set(T_SENDER, pid);
    p.heap_mut().abi.seq_trace_clock += 1;
    token.set(T_SERIAL, make_small(p.heap().abi.seq_trace_clock));
    token.set(T_LASTCNT, make_small(p.heap().abi.seq_trace_lastcnt));
}

/// `erlang:system_flag(sequential_tracer, Value)`.
// Port of erts/emulator/beam/bif.c (system_flag_2, am_sequential_tracer), OTP-29.1.1.
pub(crate) fn set_system_tracer(p: &mut crate::CP<'_>, value: Term) -> Term {
    let new = if value == Term::atom(atoms::FALSE) {
        ErtsTracer::nil()
    } else {
        match crate::trace::erts_term_to_tracer(None, value) {
            Some(tracer) => tracer,
            None => return erts_bif_prep_error(p, exc::EXC_BADARG),
        }
    };
    let Some(old) = crate::erl_trace::erts_set_system_seq_tracer(new) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    crate::trace::erts_tracer_to_term(&mut ProcessHeapHandle(p.heap_mut()), old.word())
}

// Port of erts/emulator/beam/erl_bif_info.c (system_info_1, am_sequential_tracer), OTP-29.1.1.
pub(crate) fn system_tracer_info(p: &mut crate::CP<'_>) -> Term {
    let tracer = crate::erl_trace::erts_get_system_seq_tracer();
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let value = crate::trace::erts_tracer_to_term(&mut heap, tracer);
    TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::SEQUENTIAL_TRACER), value)
}

/// `call_enabled_tracer(seq_tracer, NULL, TRACE_FUN_ENABLED, am_seq_trace, Tracee) == am_trace`.
fn wants_seq_trace(tracer: Term, tracee: Term) -> bool {
    crate::trace::call_enabled_tracer(
        tracer,
        None,
        crate::trace::ErtsTracerOpt::Enabled,
        Term::atom(atoms::SEQ_TRACE),
        tracee,
    ) == Term::atom(atoms::TRACE)
}

/// The token of a `*_TT` distribution operation, as the peer's control message carries it.
/// `None`: the peer cannot take the label (`can_send_seqtrace_token`), the token is left out.
// Port of erts/emulator/beam/dist.c (can_send_seqtrace_token), OTP-29.1.1.
pub(crate) fn dist_token_for(token: Term, big_labels: bool) -> Option<Term> {
    const TAG_IMMED1_SIZE: u32 = 4;
    let label = t_elem(token, T_LABEL);
    (big_labels
        || label.as_small().is_some_and(|label| {
            label <= i64::from(i32::MAX >> TAG_IMMED1_SIZE)
                && label >= i64::from(i32::MIN >> TAG_IMMED1_SIZE)
        }))
    .then_some(token)
}

/// `seq_trace_update_serial(sender)` and the send event of `erts_send_message`: the token the
/// message then carries (`SEQ_TRACE_TOKEN(sender)`, copied by the caller).
// Port of erts/emulator/beam/erl_message.c:739-757 (erts_send_message, seq trace), OTP-29.1.1.
pub(crate) fn on_send(c_p: *mut Process, receiver: Term, message: Term) -> Term {
    let (probe, token) = {
        let p = &mut crate::CP::bif_p(c_p.cast());
        if !has_token(p.process()) {
            return Term::NIL;
        }
        (p.proc_ptr(), token_of(p.process()))
    };
    update_serial(c_p);
    seq_trace_output(token, message, SEND, receiver, probe.process());
    token
}

/// `ERL_MESSAGE_TOKEN(msgp)` of the matched message, at the successful receive: `NIL`
/// clears the process token, `am_undefined` leaves it, a token tuple is adopted without a
/// copy.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1092-1146 (beam_jit_remove_message),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn remove_message_token(p: &mut crate::CP<'_>, token: Term, message: Term) {
    if token == Term::NIL {
        p.heap_mut().abi.seq_trace_token = Term::NIL;
    } else if token != Term::atom(arinsal_term::atoms::UNDEFINED) {
        on_receive(p, token, message);
    }
}

#[cold]
#[inline(never)]
fn on_receive(p: &mut crate::CP<'_>, token: Term, message: Term) {
    p.heap_mut().abi.seq_trace_token = token;
    let serial = t_unsigned(token, T_SERIAL);
    p.heap_mut().abi.seq_trace_lastcnt = serial;
    p.heap_mut().abi.seq_trace_clock = p.heap().abi.seq_trace_clock.max(serial);
    let tracee = p.process();
    seq_trace_output(token, message, RECEIVE, tracee.pid().into(), tracee);
}

/// Emit the sequential trace send event for an exit signal prepared by `send_gen_exit_signal`,
/// taking the receiver's MSGQ lock and checking `!ERTS_PROC_IS_EXITING(rp)`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1844-1872 (do_seq_trace_output), OTP-29.1.1.
pub(crate) fn do_seq_trace_output(
    c_p: &Process,
    to_pid: Pid,
    to: Term,
    token: Term,
    message: Term,
) {
    crate::erts_proc_sched_data_ref(c_p, |esdp| {
        crate::erts_proc_lookup_raw(esdp, to_pid, |rp| {
            let rp = rp.proc_ref();
            let _msgq = rp.lock_msgq();
            if rp.proc_state().load(std::sync::atomic::Ordering::Relaxed) & crate::psflg::EXITING
                == 0
            {
                seq_trace_output(token, message, SEND, to, rp);
            }
        });
    });
}

/// The parent's side of a spawn with a token: bump the parent's serial and copy its token to
/// the child's heap (`SEQ_TRACE_TOKEN(p) = copy_struct(token, ...)`), with the child's
/// counters at the token's serial.
// Port of erts/emulator/beam/erl_process.c:12786-12833 (erl_create_process, seq trace),
// OTP-29.1.1.
pub(crate) fn spawn_prepare(p: &mut crate::CP<'_>, child: &mut crate::CP<'_>) {
    update_serial(p.as_ptr());
    let token = token_of(p.process());
    let words = arinsal_term::size_object(token);
    let heap = child.heap_mut();
    heap.abi.seq_trace_token = arinsal_term::copy_struct(token, heap, words);
    // The counters behave the same way on spawning as they do on messages.
    let serial = t_unsigned(token, T_SERIAL);
    heap.abi.seq_trace_clock = serial;
    heap.abi.seq_trace_lastcnt = serial;
}

/// Clear the active and queued tokens in every process.
// Port of erts/emulator/beam/bif.c (system_flag_2, am_reset_seq_trace), OTP-29.1.1.
pub(crate) fn clear_all(esdp: &crate::ErtsSchedulerData) {
    crate::erts_reset_seq_trace(
        esdp,
        |p: &mut crate::CP<'_>| {
            let abi = &mut p.heap_mut().abi;
            abi.seq_trace_token = Term::NIL;
            abi.seq_trace_clock = 0;
            abi.seq_trace_lastcnt = 0;
        },
        |p: &mut crate::CP<'_>| p.erts_proc_sig_clear_seq_trace_tokens(),
        crate::process::sig_queue::clear_seq_trace_token,
    );
}

/// `LOCAL_HEAP_SIZE` of `seq_trace_output_generic`.
const LOCAL_HEAP_SIZE: usize = 64;

/// `seq_trace_output(token, msg, type, receiver, process)`: an event of `process`.
// Port of erts/emulator/beam/erl_trace.c (seq_trace_output), OTP-29.1.1.
pub(crate) fn seq_trace_output(
    token: Term,
    msg: Term,
    kind: u64,
    receiver: Term,
    process: &Process,
) {
    seq_trace_output_generic(token, msg, kind, receiver, Some(process), Term::NIL);
}

/// `seq_trace_output_exit(token, msg, type, receiver, exitfrom)`: the event of an exit signal
/// from `exitfrom`, whose message is `{'EXIT', ExitFrom, Reason}`.
// Port of erts/emulator/beam/erl_trace.c (seq_trace_output_exit), OTP-29.1.1.
pub(crate) fn seq_trace_output_exit(
    token: Term,
    msg: Term,
    kind: u64,
    receiver: Term,
    exitfrom: Term,
) {
    seq_trace_output_generic(token, msg, kind, receiver, None, exitfrom);
}

/// When the token asks for events of `kind`, the system sequential tracer gets
/// `{seq_trace, Label, {Type, {Lastcnt, Serial}, Sender, Receiver, Msg} [, Timestamp]}`.
///
/// The tuples are built in a temporary heap on the stack that refers to `msg` and the token
/// in place, never on the process heap: the receive event is emitted inside remove_message,
/// after a test_heap reserved space. The tracer module copies what it sends.
// Port of erts/emulator/beam/erl_trace.c (seq_trace_output_generic), OTP-29.1.1.
fn seq_trace_output_generic(
    token: Term,
    msg: Term,
    kind: u64,
    receiver: Term,
    process: Option<&Process>,
    exitfrom: Term,
) {
    let seq_tracer = crate::erl_trace::erts_get_system_seq_tracer();
    if token == Term::NIL
        || process.is_some_and(|p| p.erts_trace_flags() & crate::F_SENSITIVE != 0)
        || seq_tracer == Term::NIL
        || !wants_seq_trace(
            seq_tracer,
            process.map_or(Term::atom(atoms::UNDEFINED), |p| p.pid().into()),
        )
    {
        return;
    }
    let flags = t_flags(token);
    if flags & kind == 0 {
        return;
    }
    let type_atom = Term::atom(match kind {
        SEND => atoms::SEND,
        RECEIVE => atoms::RECEIVE,
        _ => atoms::PRINT,
    });
    // `DeclareTmpHeapNoproc(local_heap, LOCAL_HEAP_SIZE)`.
    let mut local_heap = [const { MaybeUninit::<u64>::uninit() }; LOCAL_HEAP_SIZE];
    let mut factory = TemporaryHeapFactory::tmp_init(&mut local_heap, ErtsAlcType::TMP);
    let mut hp = TermBuilder::new(&mut factory);
    let lastcnt_serial = hp.tuple2(t_elem(token, T_LASTCNT), t_elem(token, T_SERIAL));
    let msg = if exitfrom == Term::NIL {
        msg
    } else {
        hp.tuple(&[Term::atom(atoms::EXIT_2), exitfrom, msg])
            .expect("a 3-tuple fits the local heap")
    };
    let mess = hp
        .tuple(&[
            type_atom,
            lastcnt_serial,
            t_elem(token, T_SENDER),
            receiver,
            msg,
        ])
        .expect("a 5-tuple fits the local heap");
    let mut seq_tracer_flags = 0;
    for (seq_flag, trace_flag) in [
        (TIMESTAMP, crate::trace::TIMESTAMP),
        (STRICT_MONOTONIC, crate::trace::STRICT_MONOTONIC_TIMESTAMP),
        (MONOTONIC, crate::trace::MONOTONIC_TIMESTAMP),
    ] {
        if flags & seq_flag != 0 {
            seq_tracer_flags |= trace_flag;
        }
    }
    crate::trace::send_seq_trace(
        process,
        seq_tracer,
        seq_tracer_flags,
        t_elem(token, T_LABEL),
        mess,
    );
}

/// `new_seq_trace_token(p, ensure_new_heap)`: a process without a token gets
/// `{0, 0, 0, Self, LastCnt}` on its heap; with `ensure_new_heap`, a token below
/// `high_water` is first copied to the young heap, so a boxed label stored into it never
/// points from a mature tuple to younger data.
// Port of erts/emulator/beam/erl_bif_trace.c (new_seq_trace_token), OTP-29.1.1.
fn new_seq_trace_token(p: &mut crate::CP<'_>, pid: Pid, ensure_new_heap: bool) -> Term {
    let token = token_of(p.process());
    let token = if token == Term::NIL {
        let lastcnt = make_small(p.heap().abi.seq_trace_lastcnt);
        let zero = make_small(0);
        let from = pid.to_term().expect("a local process has an internal pid");
        TermBuilder::new(p.heap_mut())
            .tuple(&[zero, zero, zero, from, lastcnt])
            .expect("a token tuple fits HAlloc")
    } else if ensure_new_heap {
        let address = (token.tagged_word() & !3) as usize;
        let young =
            p.heap().abi.high_water as usize <= address && address < p.heap().abi.hend as usize;
        if young {
            token
        } else {
            let elements: [Term; T_ARITY] = std::array::from_fn(|index| t_elem(token, index));
            TermBuilder::new(p.heap_mut())
                .tuple(&elements)
                .expect("a token tuple fits HAlloc")
        }
    } else {
        token
    };
    p.heap_mut().abi.seq_trace_token = token;
    token
}

/// `erts_seq_trace(p, arg1, arg2, build_result)`: set one component of the token of `p`;
/// `THE_NON_VALUE` for a bad item or value, else the old value when `build_result`, else
/// `true`. `seq_trace/2` is `build_result = 1`, the `set_seq_token` match instruction `0`.
// Port of erts/emulator/beam/erl_bif_trace.c:3035-3131 (erts_seq_trace), OTP-29.1.1.
pub(crate) fn erts_seq_trace(
    p: &mut crate::CP<'_>,
    pid: Pid,
    (arg1, arg2): (Term, Term),
    build_result: bool,
) -> Term {
    let mut old_value = Term::atom(arinsal_term::atoms::TRUE);
    let Some(name) = arg1
        .as_atom()
        .and_then(|atom| arinsal_term::global_atoms().text(atom))
    else {
        return Term::NON_VALUE;
    };
    let true_ = Term::atom(arinsal_term::atoms::TRUE);
    let false_ = Term::atom(arinsal_term::atoms::FALSE);
    if let Some(bit) = flag_bit(name)
        && (arg2 == true_ || arg2 == false_)
    {
        let token = t_tuple(new_seq_trace_token(p, pid, false));
        let flags = token
            .get(T_FLAGS)
            .and_then(Term::as_small)
            .expect("token flags") as u64;
        if build_result {
            old_value = if flags & bit != 0 { true_ } else { false_ };
        }
        let flags = if arg2 == true_ {
            flags | bit
        } else {
            flags & !bit
        };
        token.set(T_FLAGS, make_small(flags));
        return old_value;
    }
    match name {
        "label" => {
            let token = t_tuple(new_seq_trace_token(p, pid, !arg2.is_immed()));
            if build_result {
                old_value = token.get(T_LABEL).expect("token label");
            }
            token.set(T_LABEL, arg2);
            old_value
        }
        "serial" => {
            let Some((lastcnt, serial)) = Tuple::try_from(arg2)
                .ok()
                .filter(|tuple| tuple.arity() == 2)
                .and_then(|tuple| {
                    let lastcnt = tuple.get(0)?;
                    let serial = tuple.get(1)?;
                    (lastcnt.as_small().is_some() && serial.as_small().is_some())
                        .then_some((lastcnt, serial))
                })
            else {
                return Term::NON_VALUE;
            };
            let token = new_seq_trace_token(p, pid, false);
            if build_result {
                old_value = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
                    .tuple(&[t_elem(token, T_LASTCNT), t_elem(token, T_SERIAL)])
                    .expect("HAlloc does not fail");
            }
            let tuple = t_tuple(token);
            tuple.set(T_LASTCNT, lastcnt);
            tuple.set(T_SERIAL, serial);
            p.heap_mut().abi.seq_trace_clock = serial.as_small().expect("small serial") as u64;
            p.heap_mut().abi.seq_trace_lastcnt = lastcnt.as_small().expect("small lastcnt") as u64;
            old_value
        }
        "sequential_trace_token" => {
            if arg2 != Term::NIL {
                return Term::NON_VALUE;
            }
            if build_result {
                old_value = p.heap().abi.seq_trace_token;
            }
            p.heap_mut().abi.seq_trace_token = Term::NIL;
            old_value
        }
        _ => Term::NON_VALUE,
    }
}

// Port of erts/emulator/beam/erl_process.h:1820-1832 (SEQ_TRACE_* flags), OTP-29.1.1.
fn flag_bit(name: &str) -> Option<u64> {
    Some(match name {
        "send" => SEND,
        "receive" => RECEIVE,
        "print" => PRINT,
        "timestamp" => TIMESTAMP,
        "monotonic_timestamp" => MONOTONIC,
        "strict_monotonic_timestamp" => STRICT_MONOTONIC,
        _ => return None,
    })
}

// Port of erts/emulator/beam/erl_bif_trace.c:3157-3214 (erl_seq_trace_info), OTP-29.1.1.
pub(crate) fn info(p: &mut crate::CP<'_>, component: Term) -> Term {
    let Some(name) = component
        .as_atom()
        .and_then(|atom| arinsal_term::global_atoms().text(atom))
    else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let bit = flag_bit(name);
    let token = token_of(p.process());
    let true_ = Term::atom(arinsal_term::atoms::TRUE);
    let false_ = Term::atom(arinsal_term::atoms::FALSE);
    let value = if token == Term::NIL {
        if bit.is_some() || name == "spawn" {
            false_
        } else if matches!(name, "label" | "serial") {
            return Term::NIL;
        } else {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
    } else if let Some(bit) = bit {
        if t_flags(token) & bit != 0 {
            true_
        } else {
            false_
        }
    } else if name == "label" {
        t_elem(token, T_LABEL)
    } else if name == "serial" {
        let Ok(serial) = TermBuilder::new(p.heap_mut())
            .tuple(&[t_elem(token, T_LASTCNT), t_elem(token, T_SERIAL)])
        else {
            return erts_bif_prep_error(p, exc::EXC_UNDEF);
        };
        serial
    } else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    TermBuilder::new(p.heap_mut())
        .tuple(&[component, value])
        .unwrap_or_else(|_| erts_bif_prep_error(p, exc::EXC_UNDEF))
}

// Port of erts/emulator/beam/erl_bif_trace.c:3229-3258 (seq_trace_print), OTP-29.1.1.
pub(crate) fn print(p: &mut crate::CP<'_>, label: Option<Term>, message: Term) -> Term {
    let token = token_of(p.process());
    if token == Term::NIL {
        return Term::atom(arinsal_term::atoms::FALSE);
    }
    if let Some(label) = label
        && !arinsal_term::exact_eq(label, t_elem(token, T_LABEL))
    {
        return Term::atom(arinsal_term::atoms::FALSE);
    }
    update_serial(p.as_ptr());
    seq_trace_output(
        token_of(p.process()),
        message,
        PRINT,
        Term::NIL,
        p.process(),
    );
    Term::atom(arinsal_term::atoms::TRUE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};

    #[test]
    fn seq_trace_label_flags_and_serial_are_mutable() {
        let mut process = crate::boot::test_empty_process();
        let pid = Pid::new(8101, 1);
        let label = Term::small(99).unwrap();
        assert_ne!(
            erts_seq_trace(
                &mut process.c_p(),
                pid,
                (Term::atom(arinsal_term::atoms::LABEL), label),
                true,
            ),
            Term::NON_VALUE
        );
        assert_ne!(
            erts_seq_trace(
                &mut process.c_p(),
                pid,
                (
                    Term::atom(arinsal_term::atoms::SEND),
                    Term::atom(arinsal_term::atoms::TRUE),
                ),
                true,
            ),
            Term::NON_VALUE
        );
        let token = token_of(&process);
        similar_asserts::assert_eq!(t_elem(token, T_LABEL), label);
        similar_asserts::assert_eq!(t_flags(token) & SEND != 0, true);
    }

    #[test]
    fn seq_trace_reset_clears_active_tokens() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping seq_trace reset differential test");
            return;
        };
        let source = r#"-module(seq_trace_reset).
-export([run/0]).
run() ->
    Parent = self(),
    Child = spawn(fun() ->
        seq_trace:set_token(label, 25),
        Parent ! {ready, self()},
        receive stop -> ok end
    end),
    receive {ready, Child} -> ok end,
    seq_trace:set_token(label, 7),
    {label, 7} = seq_trace:get_token(label),
    true = seq_trace:reset_trace(),
    Result = {seq_trace:get_token(label), process_info(Child, sequential_trace_token)},
    Child ! stop,
    Result.
"#;
        let beam = reference
            .compile_named("seq_trace_reset", source, &[])
            .unwrap();
        reference.load("seq_trace_reset", &beam).unwrap();
        let CallResult::Ok(expected) = reference.call("seq_trace_reset", "run", &[]) else {
            panic!("reference reset failed");
        };
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm.eval_scheduled("seq_trace_reset", "run", &[], 2).unwrap();
        similar_asserts::assert_eq!(actual.term, expected);
    }

    #[test]
    fn seq_trace_three_process_chain_matches_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping sequential trace differential test");
            return;
        };
        let source = r#"-module(seq_trace_chain). -export([run/0]).
run() ->
  Parent=self(),
  Tracer=spawn(fun() -> gather(6, Parent, []) end),
  seq_trace:set_system_tracer(Tracer),
  C=spawn(fun() -> receive {Parent,step2} -> Parent ! done end end),
  B=spawn(fun() -> receive {C,step1} -> C ! {Parent,step2} end end),
  seq_trace:set_token(label,77), seq_trace:set_token(send,true), seq_trace:set_token('receive',true),
  B ! {C,step1}, receive done -> ok end,
  receive {trace_result,Events} -> Events end.
gather(0, Parent, Acc) -> Parent ! {trace_result,lists:reverse(Acc)};
gather(N, Parent, Acc) -> receive
  {seq_trace,77,{Type,Serial,_From,_To,Info}} -> gather(N-1, Parent, [{Type,Serial,msg_tag(Info)}|Acc])
end.
msg_tag({_,Tag}) -> Tag;
msg_tag(Tag) -> Tag."#;
        let beam = reference
            .compile_named("seq_trace_chain", source, &[])
            .unwrap();
        reference.load("seq_trace_chain", &beam).unwrap();
        let expected = reference.call("seq_trace_chain", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm.eval_scheduled("seq_trace_chain", "run", &[], 2).unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn seq_trace_timestamps_use_runtime_clock_match_otp() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping sequential trace timestamp differential test");
            return;
        };
        let source = r#"-module(seq_trace_timestamps). -export([run/0]).
run() ->
  Parent=self(), Tracer=spawn(fun() -> tracer(Parent) end),
  seq_trace:set_system_tracer(Tracer), seq_trace:set_token(label,1),
  Result={check(timestamp),check(monotonic_timestamp),check(strict_monotonic_timestamp)},
  seq_trace:set_system_tracer(false), Tracer ! stop, Result.
tracer(Parent) ->
  receive
    {seq_trace,1,{print,_,_,_,Mode},Stamp} ->
      Parent ! {seq_trace_stamp,Mode,Stamp}, tracer(Parent);
    stop -> ok
  end.
clear_timestamps() ->
  seq_trace:set_token(timestamp,false),
  seq_trace:set_token(monotonic_timestamp,false),
  seq_trace:set_token(strict_monotonic_timestamp,false).
check(timestamp) ->
  clear_timestamps(), seq_trace:set_token(timestamp,true),
  ok=seq_trace:print(timestamp),
  receive
    {seq_trace_stamp,timestamp,{Mega,Seconds,Micros}} ->
      is_integer(Mega) andalso is_integer(Seconds) andalso is_integer(Micros)
  after 1000 -> false end;
check(monotonic_timestamp) ->
  clear_timestamps(), seq_trace:set_token(monotonic_timestamp,true),
  Before=erlang:monotonic_time(nanosecond), ok=seq_trace:print(monotonic_timestamp),
  After=erlang:monotonic_time(nanosecond),
  receive
    {seq_trace_stamp,monotonic_timestamp,Stamp} ->
      is_integer(Stamp) andalso Before =< Stamp andalso Stamp =< After
  after 1000 -> false end;
check(strict_monotonic_timestamp) ->
  clear_timestamps(), seq_trace:set_token(strict_monotonic_timestamp,true),
  Before=erlang:monotonic_time(nanosecond), ok=seq_trace:print(strict_monotonic_timestamp),
  After=erlang:monotonic_time(nanosecond),
  receive
    {seq_trace_stamp,strict_monotonic_timestamp,{Stamp,Unique}} ->
      is_integer(Unique) andalso is_integer(Stamp) andalso Before =< Stamp andalso Stamp =< After
  after 1000 -> false end."#;
        let beam = reference
            .compile_named("seq_trace_timestamps", source, &[])
            .unwrap();
        reference.load("seq_trace_timestamps", &beam).unwrap();
        let expected = reference.call("seq_trace_timestamps", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("seq_trace_timestamps", "run", &[], 2)
            .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }

    #[test]
    fn seq_trace_link_exit_uses_receiver_sensitivity() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping sequential trace exit differential test");
            return;
        };
        let source = r#"-module(seq_trace_sensitive_exit). -export([run/0]).
run() ->
  Tracer=spawn(fun() -> receive after infinity -> ok end end),
  seq_trace:set_system_tracer(Tracer),
  false=process_flag(sensitive,true),
  Echo=spawn_link(fun() -> receive {Pid,Msg} -> Pid ! {reply,Msg} end end),
  seq_trace:set_token(label,17),
  seq_trace:set_token('receive',true),
  seq_trace:set_token(send,true),
  Echo ! {self(),hello},
  receive {reply,hello} -> ok end,
  Ref=erlang:trace_delivered(all),
  receive {trace_delivered,all,Ref} -> ok end,
  {messages,Messages}=process_info(Tracer,messages),
  unlink(Echo), exit(Echo,kill), unlink(Tracer), exit(Tracer,kill),
  [{Type,Serial,msg_tag(Info)} || {seq_trace,17,{Type,Serial,_,_,Info}} <- Messages].
msg_tag({_,Tag}) -> Tag;
msg_tag(Tag) -> Tag."#;
        let beam = reference
            .compile_named("seq_trace_sensitive_exit", source, &[])
            .unwrap();
        reference.load("seq_trace_sensitive_exit", &beam).unwrap();
        let expected = reference.call("seq_trace_sensitive_exit", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("seq_trace_sensitive_exit", "run", &[], 2)
            .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }
}
