//! Port of erts/emulator/beam/erl_trace.c and erl_bif_trace.c sequential tracing state.
//!
//! `SEQ_TRACE_TOKEN(p)` is a term on the process heap: `NIL`, or the five-tuple
//! `{Flags, Label, Serial, From, LastCnt}` (erl_process.h SEQ_TRACE_T_*). Messages carry their
//! own copy in `ERL_MESSAGE_TOKEN`.

use crate::process::Message;
use crate::{Process, VmError};
use arinsal_etf::OwnedTerm;
use arinsal_sched::{Pid, RunCtx};
use arinsal_term::raw::Tuple;
use arinsal_term::{Term, TermBuilder, from_owned, to_owned};

const SEND: u64 = 1;
const RECEIVE: u64 = 2;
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

/// The token tuple's view (`tuple_val(token)`).
#[inline(always)]
fn t_tuple(token: Term) -> Tuple<'static> {
    Tuple::try_from(token)
        .ok()
        .filter(|tuple| tuple.arity() == 5)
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

struct SeqEvent {
    kind: &'static str,
    receiver: OwnedTerm,
    info: OwnedTerm,
}

fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::BADARG,
    )))
}

/// The `enabled` answer of the system tracer for `tracee` (erl_tracer_nif.c:114-140): a pid or
/// port tracer that is dead, or is the tracee itself, discards. A module tracer is asked when
/// the event is delivered. `None` means no system tracer is set.
fn tracer_enabled(process: &Process, tracee: Pid) -> Option<bool> {
    let tracer = crate::erl_trace::get_system_seq_tracer()?;
    match tracer.as_ref() {
        OwnedTerm::Pid { .. } => {
            let pid = to_pid_term(&tracer)?;
            Some(
                pid != tracee
                    && process
                        .runtime
                        .scheduler()
                        .ok()
                        .is_some_and(|scheduler| scheduler.lookup(pid)),
            )
        }
        OwnedTerm::Port { .. } => Some(true),
        OwnedTerm::Tuple(_) => Some(true),
        _ => None,
    }
}

fn to_pid_term(term: &OwnedTerm) -> Option<Pid> {
    let OwnedTerm::Pid { id, serial, .. } = term else {
        return None;
    };
    Some(Pid::new(*id, *serial))
}

/// `seq_trace_update_serial(p)`: the token's sender, serial and lastcnt are written in place.
/// `pid` is `p->common.id`.
// Port of erts/emulator/beam/erl_trace.c:918-940 (seq_trace_update_serial), OTP-29.1.1.
pub(crate) fn update_serial(process: &mut Process, pid: Pid) -> bool {
    if !has_token(process) || tracer_enabled(process, pid) == Some(false) {
        return false;
    }
    let token = t_tuple(token_of(process));
    token.set(
        T_SENDER,
        pid.to_term().expect("a local process has an internal pid"),
    );
    process.heap.abi.seq_trace_clock += 1;
    token.set(T_SERIAL, make_small(process.heap.abi.seq_trace_clock));
    token.set(T_LASTCNT, make_small(process.heap.abi.seq_trace_lastcnt));
    true
}

// Port of erts/emulator/beam/erl_trace.c (`erts_set_system_seq_tracer`), OTP-29.1.1.
pub(crate) fn set_system_tracer(process: &mut Process, value: Term) -> Result<Term, VmError> {
    let module_state = if value.classify() == arinsal_term::TermKind::Tuple {
        let (module, _) = crate::natives::proc::tuple2(value).ok_or_else(badarg)?;
        let module = module
            .as_atom()
            .and_then(|atom| arinsal_term::global_atoms().text(atom))
            .ok_or_else(badarg)?;
        if !crate::natives::nif::has_tracer_nifs(module) {
            return Err(badarg());
        }
        true
    } else {
        false
    };
    if value != Term::atom(arinsal_term::atoms::FALSE)
        && Pid::from_term(value).is_none()
        && !value.is_port()
        && !module_state
    {
        return Err(badarg());
    }
    if let Some(pid) = Pid::from_term(value)
        && !process
            .runtime
            .scheduler()
            .ok()
            .is_some_and(|scheduler| scheduler.lookup(pid))
    {
        return Err(badarg());
    }
    let next = if value == Term::atom(arinsal_term::atoms::FALSE) {
        None
    } else {
        Some(std::sync::Arc::new(to_owned(value).map_err(|_| badarg())?))
    };
    let old = crate::erl_trace::set_system_seq_tracer(next)
        .map_or_else(|| OwnedTerm::atom("false"), |tracer| (*tracer).clone());
    from_owned(
        &old,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|e| VmError::Unsupported(format!("seq tracer: {e:?}")))
}

// Port of erts/emulator/beam/erl_trace.c (`erts_get_system_seq_tracer`), OTP-29.1.1.
pub(crate) fn system_tracer_info(process: &mut Process) -> Result<Term, VmError> {
    let value = crate::erl_trace::get_system_seq_tracer()
        .map_or_else(|| OwnedTerm::atom("false"), |tracer| (*tracer).clone());
    let value = from_owned(
        &value,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|e| VmError::Unsupported(format!("seq tracer info: {e:?}")))?;
    TermBuilder::new(&mut process.heap)
        .tuple(&[Term::atom(arinsal_term::atoms::SEQUENTIAL_TRACER), value])
        .map_err(|e| VmError::Unsupported(format!("seq tracer info tuple: {e:?}")))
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

pub(crate) fn get_token_term(process: &mut Process, _pid: Pid) -> Result<Term, VmError> {
    Ok(token_of(process))
}

/// `seq_trace_update_serial(sender)` and the send event of `erts_send_message`: the token the
/// message then carries (`SEQ_TRACE_TOKEN(sender)`, copied by the caller).
// Port of erts/emulator/beam/erl_message.c:739-757 (erts_send_message, seq trace), OTP-29.1.1.
pub(crate) fn on_send(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    pid: Pid,
    receiver: Term,
    message: Term,
) -> Term {
    update_serial(process, pid);
    let token = token_of(process);
    if let (Ok(receiver), Ok(message)) = (to_owned(receiver), to_owned(message)) {
        emit(
            process,
            ctx,
            pid,
            token,
            SeqEvent {
                kind: "send",
                receiver,
                info: message,
            },
        );
    }
    token
}

/// `ERL_MESSAGE_TOKEN(msgp)` of the matched message, at the successful receive: `NIL`
/// clears the process token, `am_undefined` leaves it, a token tuple is adopted without a
/// copy.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:1092-1146 (beam_jit_remove_message),
// OTP-29.1.1.
#[inline(always)]
pub(crate) fn remove_message_token(process: &mut Process, token: Term, message: Term) {
    if token == Term::NIL {
        process.heap.abi.seq_trace_token = Term::NIL;
    } else if token != Term::atom(arinsal_term::atoms::UNDEFINED) {
        on_receive(process, token, message);
    }
}

#[cold]
#[inline(never)]
fn on_receive(process: &mut Process, token: Term, message: Term) {
    process.heap.abi.seq_trace_token = token;
    let serial = t_unsigned(token, T_SERIAL);
    process.heap.abi.seq_trace_lastcnt = serial;
    process.heap.abi.seq_trace_clock = process.heap.abi.seq_trace_clock.max(serial);
    let Some(pid) = process.self_pid() else {
        return;
    };
    let message = to_owned(message).unwrap_or_else(|_| OwnedTerm::atom("undefined"));
    let receiver = pid
        .to_term()
        .and_then(|p| to_owned(p).ok())
        .unwrap_or_else(|| OwnedTerm::atom("undefined"));
    emit(
        process,
        None,
        pid,
        token,
        SeqEvent {
            kind: "receive",
            receiver,
            info: message,
        },
    );
}

/// A link exit signal sent by an exiting process: a send of `{'EXIT', From, Reason}`. Returns
/// the token the signal carries (`SEQ_TRACE_TOKEN(c_p)`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1700-1703,1827,1844-1870
// (send_gen_exit_signal, do_seq_trace_output), OTP-29.1.1.
pub(crate) fn on_exit_signal(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    to: Pid,
    reason: Term,
) -> Term {
    let from = ctx.pid();
    update_serial(process, from);
    let token = token_of(process);
    let owned = |term: Option<Term>| {
        term.and_then(|term| to_owned(term).ok())
            .unwrap_or_else(|| OwnedTerm::atom("undefined"))
    };
    let message = OwnedTerm::tuple(vec![
        OwnedTerm::atom("EXIT"),
        owned(from.to_term()),
        owned(Some(reason)),
    ]);
    emit(
        process,
        Some(ctx),
        to,
        token,
        SeqEvent {
            kind: "send",
            receiver: owned(to.to_term()),
            info: message,
        },
    );
    token
}

/// The parent's side of a spawn with a token: bump the parent's serial and copy its token to
/// the child's heap (`SEQ_TRACE_TOKEN(p) = copy_struct(token, ...)`), with the child's
/// counters at the token's serial.
// Port of erts/emulator/beam/erl_process.c:12786-12833 (erl_create_process, seq trace),
// OTP-29.1.1.
pub(crate) fn spawn_prepare(parent: &mut Process, parent_pid: Pid, child: &mut Process) {
    update_serial(parent, parent_pid);
    let token = token_of(parent);
    let words = arinsal_term::size_object(token);
    child.heap.abi.seq_trace_token =
        arinsal_term::copy_struct(token, &mut child.heap, words).expect("token fits HAlloc");
    // The counters behave the same way on spawning as they do on messages.
    let serial = t_unsigned(token, T_SERIAL);
    child.heap.abi.seq_trace_clock = serial;
    child.heap.abi.seq_trace_lastcnt = serial;
}

/// The spawn request presented as a message sent and received, with the token `request`
/// the child got.
// Port of erts/emulator/beam/erl_process.c:12818-12828 (erl_create_process: simulate
// spawn_request message), OTP-29.1.1.
pub(crate) fn spawn_request_events(
    parent: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    request: Term,
    child: Pid,
    message: OwnedTerm,
) {
    let parent_pid = ctx.pid();
    for kind in ["send", "receive"] {
        emit(
            parent,
            Some(&mut *ctx),
            parent_pid,
            request,
            SeqEvent {
                kind,
                receiver: term_of(child),
                info: message.clone(),
            },
        );
    }
}

/// The simulated spawn reply of a synchronous spawn, sent with the child's updated token
/// `reply` and received by the parent at once.
// Port of erts/emulator/beam/erl_process.c:12980-13003 (erl_create_process: synchronous
// spawn), OTP-29.1.1.
pub(crate) fn spawn_reply_events(
    parent: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    reply: Term,
    message: OwnedTerm,
) {
    let parent_pid = ctx.pid();
    let serial = t_unsigned(reply, T_SERIAL);
    emit(
        parent,
        Some(&mut *ctx),
        parent_pid,
        reply,
        SeqEvent {
            kind: "send",
            receiver: term_of(parent_pid),
            info: message.clone(),
        },
    );
    // Update parent as if receive...
    parent.heap.abi.seq_trace_lastcnt = serial;
    parent.heap.abi.seq_trace_clock = serial;
    emit(
        parent,
        Some(ctx),
        parent_pid,
        reply,
        SeqEvent {
            kind: "receive",
            receiver: term_of(parent_pid),
            info: message,
        },
    );
}

/// The send event of `erts_send_local_spawn_reply` for the copy `token` of the child's token.
// Port of erts/emulator/beam/erl_process.c:13175-13181 (erts_send_local_spawn_reply),
// OTP-29.1.1.
pub(crate) fn spawn_reply_send_event(parent: &mut Process, token: Term, message: Term) {
    let Some(parent_pid) = parent.self_pid() else {
        return;
    };
    let message = to_owned(message).unwrap_or_else(|_| OwnedTerm::atom("undefined"));
    emit(
        parent,
        None,
        parent_pid,
        token,
        SeqEvent {
            kind: "send",
            receiver: term_of(parent_pid),
            info: message,
        },
    );
}

fn term_of(pid: Pid) -> OwnedTerm {
    pid.to_term()
        .and_then(|term| to_owned(term).ok())
        .unwrap_or_else(|| OwnedTerm::atom("undefined"))
}

/// Clear the active and queued tokens in every process.
// Port of erts/emulator/beam/bif.c (system_flag_2, am_reset_seq_trace), OTP-29.1.1.
pub(crate) fn clear_all(esdp: &arinsal_sched::ErtsSchedulerData<Process>) {
    arinsal_sched::erts_reset_seq_trace(
        esdp,
        |process| {
            process.heap.abi.seq_trace_token = Term::NIL;
            process.heap.abi.seq_trace_clock = 0;
            process.heap.abi.seq_trace_lastcnt = 0;
        },
        Process::erts_proc_sig_clear_seq_trace_tokens,
        crate::process::sig_queue::clear_seq_trace_token,
    );
}

fn emit(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    tracee: Pid,
    token: Term,
    event: SeqEvent,
) {
    // Port of erts/emulator/beam/erl_trace.c:964-1024 (seq_trace_output_generic), OTP-29.1.1.
    // The event is built in a local heap (erts' `local_heap`), never on the process heap:
    // the receive event is emitted inside remove_message, after a test_heap reserved space.
    let flag = match event.kind {
        "send" => SEND,
        "receive" => RECEIVE,
        _ => PRINT,
    };
    if token == Term::NIL || t_flags(token) & flag == 0 {
        return;
    }
    if crate::trace::is_sensitive(process, tracee) {
        return;
    }
    if tracer_enabled(process, tracee) == Some(false) {
        return;
    }
    let Some(target) = crate::erl_trace::get_system_seq_tracer() else {
        return;
    };
    let mut scratch = arinsal_term::VecHeap::new();
    let Some(target_term) = from_owned(&target, &mut scratch).ok() else {
        return;
    };
    let Ok(sender) = arinsal_term::copy_term(t_elem(token, T_SENDER), &mut scratch) else {
        return;
    };
    let Some(receiver) = from_owned(&event.receiver, &mut scratch).ok() else {
        return;
    };
    let Some(info) = from_owned(&event.info, &mut scratch).ok() else {
        return;
    };
    let serial =
        TermBuilder::new(&mut scratch).tuple(&[t_elem(token, T_LASTCNT), t_elem(token, T_SERIAL)]);
    let Ok(serial) = serial else {
        return;
    };
    let detail = TermBuilder::new(&mut scratch).tuple(&[
        crate::atom_cache::put(event.kind),
        serial,
        sender,
        receiver,
        info,
    ]);
    let Ok(detail) = detail else {
        return;
    };
    let mut values = vec![
        Term::atom(arinsal_term::atoms::SEQ_TRACE),
        Term::NIL,
        detail,
    ];
    let Ok(label) = arinsal_term::copy_term(t_elem(token, T_LABEL), &mut scratch) else {
        return;
    };
    values[1] = label;
    if t_flags(token) & (TIMESTAMP | STRICT_MONOTONIC | MONOTONIC) != 0 {
        let Some(timestamp) = trace_timestamp(&mut scratch, t_flags(token)) else {
            return;
        };
        values.push(timestamp);
    }
    let Ok(event) = TermBuilder::new(&mut scratch).tuple(&values) else {
        return;
    };
    if let Some(target_pid) = Pid::from_term(target_term)
        && let Ok(message) = Message::copy_from(event)
    {
        if let Some(ctx) = ctx {
            let _ = ctx.send(target_pid, message);
        } else if let Some(sender) = process.self_pid()
            && let Ok(scheduler) = process.runtime.scheduler()
        {
            let _ = scheduler.send(sender, target_pid, message);
        }
    } else if target_term.is_port() {
        let _ = crate::port::trace_command(process, target_term, event);
    } else if let OwnedTerm::Tuple(parts) = &*target
        && parts.len() == 2
        && let OwnedTerm::Atom(module) = &parts[0]
        && let Some(state) = from_owned(&parts[1], &mut scratch).ok()
    {
        let Some(tracee) = process.self_pid().and_then(Pid::to_term) else {
            return;
        };
        let tag = Term::atom(arinsal_term::atoms::SEQ_TRACE);
        // erl_trace.c (seq_trace_output_generic): both callbacks run with no process.
        let action = crate::natives::nif::invoke_tracer(
            None,
            None,
            module,
            "enabled",
            None,
            &[tag, state, tracee],
        );
        if action != Some(Term::atom(arinsal_term::atoms::TRACE)) {
            return;
        }
        let mut opts = Vec::new();
        if t_flags(token) & TIMESTAMP != 0 {
            opts.push((
                Term::atom(arinsal_term::atoms::TIMESTAMP),
                Term::atom(arinsal_term::atoms::TIMESTAMP),
            ));
        } else if t_flags(token) & STRICT_MONOTONIC != 0 {
            opts.push((
                Term::atom(arinsal_term::atoms::TIMESTAMP),
                Term::atom(arinsal_term::atoms::STRICT_MONOTONIC),
            ));
        } else if t_flags(token) & MONOTONIC != 0 {
            opts.push((
                Term::atom(arinsal_term::atoms::TIMESTAMP),
                Term::atom(arinsal_term::atoms::MONOTONIC),
            ));
        }
        let mut random = || arinsal_sched::erts_sched_local_random(0);
        let Ok(opts) =
            TermBuilder::new(&mut scratch).flatmap_from_pairs_with_random(&opts, &mut random)
        else {
            return;
        };
        let _ = crate::natives::nif::invoke_tracer(
            None,
            None,
            module,
            "trace",
            None,
            &[tag, state, label, detail, opts],
        );
    }
}

/// Capture the timestamp used by erts trace message construction.
// Port of erts/emulator/beam/erl_trace.c (`take_timestamp`, `write_timestamp`), OTP-29.1.1.
fn trace_timestamp(heap: &mut arinsal_term::VecHeap, flags: u64) -> Option<Term> {
    if flags & TIMESTAMP != 0 {
        let micros = arinsal_erts_process::erl_time_sup::next_now_micros()?;
        let seconds = micros.div_euclid(1_000_000);
        let stamp = [
            seconds.div_euclid(1_000_000),
            seconds.rem_euclid(1_000_000),
            micros.rem_euclid(1_000_000),
        ]
        .map(Term::small);
        let stamp = [stamp[0]?, stamp[1]?, stamp[2]?];
        return TermBuilder::new(heap).tuple(&stamp).ok();
    }

    let monotonic = TermBuilder::new(heap)
        .int_from_i128(arinsal_erts_process::erl_time_sup::monotonic_time_nanos());
    if flags & STRICT_MONOTONIC != 0 {
        let unique =
            TermBuilder::new(heap).int_from_i128(arinsal_sched::unique::next_unique_monotonic());
        return TermBuilder::new(heap).tuple(&[monotonic, unique]).ok();
    }
    Some(monotonic)
}

/// The token fields of a [`Local`] working copy.
#[derive(Clone)]
struct LocalToken {
    flags: u64,
    label: OwnedTerm,
    serial: u64,
    sender: OwnedTerm,
    lastcnt: u64,
}

/// A working copy of a process's sequential trace state, for a trace match specification's
/// `get_seq_token` / `set_seq_token`, which run without the process at hand.
pub(crate) struct Local {
    token: Option<LocalToken>,
    clock: u64,
    lastcnt: u64,
    pub(crate) changed: bool,
}

impl Local {
    pub(crate) fn of(process: &mut Process) -> Self {
        let token = token_of(process);
        let owned = |term: Term| to_owned(term).unwrap_or_else(|_| OwnedTerm::atom("undefined"));
        Self {
            token: (token != Term::NIL).then(|| LocalToken {
                flags: t_flags(token),
                label: owned(t_elem(token, T_LABEL)),
                serial: t_unsigned(token, T_SERIAL),
                sender: owned(t_elem(token, T_SENDER)),
                lastcnt: t_unsigned(token, T_LASTCNT),
            }),
            clock: process.heap.abi.seq_trace_clock,
            lastcnt: process.heap.abi.seq_trace_lastcnt,
            changed: false,
        }
    }

    /// Write the copy back: a changed token is a new tuple on the process heap
    /// (`new_seq_trace_token`).
    // Port of erts/emulator/beam/erl_bif_trace.c (new_seq_trace_token), OTP-29.1.1.
    pub(crate) fn commit(self, process: &mut Process) {
        if !self.changed {
            return;
        }
        process.heap.abi.seq_trace_clock = self.clock;
        process.heap.abi.seq_trace_lastcnt = self.lastcnt;
        process.heap.abi.seq_trace_token = match self.token {
            None => Term::NIL,
            Some(token) => {
                let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                let label = from_owned(&token.label, &mut heap).expect("a token label fits");
                let sender = from_owned(&token.sender, &mut heap).expect("a token sender fits");
                TermBuilder::new(&mut heap)
                    .tuple(&[
                        make_small(token.flags),
                        label,
                        make_small(token.serial),
                        sender,
                        make_small(token.lastcnt),
                    ])
                    .expect("a token tuple fits HAlloc")
            }
        };
    }

    pub(crate) fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// The token as `get_seq_token` returns it: the five-tuple or `[]`.
    pub(crate) fn token_owned(&self) -> OwnedTerm {
        match &self.token {
            None => OwnedTerm::Nil,
            Some(token) => OwnedTerm::tuple(vec![
                OwnedTerm::Int(token.flags as i64),
                token.label.clone(),
                OwnedTerm::Int(token.serial as i64),
                token.sender.clone(),
                OwnedTerm::Int(token.lastcnt as i64),
            ]),
        }
    }

    /// `erts_seq_trace(p, Item, Value, 1)`: set one component, return its old value; `None`
    /// is badarg.
    // Port of erts/emulator/beam/erl_bif_trace.c:3035-3131 (erts_seq_trace, new_seq_trace_token),
    // OTP-29.1.1.
    pub(crate) fn set_component(
        &mut self,
        pid: Pid,
        name: &str,
        value: &OwnedTerm,
    ) -> Option<OwnedTerm> {
        let bit = flag_bit(name);
        let boolean = match value {
            OwnedTerm::Atom(atom) if atom == "true" => Some(true),
            OwnedTerm::Atom(atom) if atom == "false" => Some(false),
            _ => None,
        };
        if bit.is_none() && !matches!(name, "label" | "serial") {
            return None;
        }
        if bit.is_some() && boolean.is_none() {
            return None;
        }
        let serial = if name == "serial" {
            let OwnedTerm::Tuple(v) = value else {
                return None;
            };
            let [OwnedTerm::Int(a), OwnedTerm::Int(b)] = v.as_slice() else {
                return None;
            };
            if *a < 0 || *b < 0 {
                return None;
            }
            Some((*a as u64, *b as u64))
        } else {
            None
        };
        let lastcnt = self.lastcnt;
        let current = self.token.get_or_insert_with(|| LocalToken {
            label: OwnedTerm::Int(0),
            flags: 0,
            serial: 0,
            sender: term_of(pid),
            lastcnt,
        });
        self.changed = true;
        Some(if let Some(bit) = bit {
            let was = current.flags & bit != 0;
            if boolean == Some(true) {
                current.flags |= bit;
            } else {
                current.flags &= !bit;
            }
            OwnedTerm::atom(if was { "true" } else { "false" })
        } else if name == "label" {
            std::mem::replace(&mut current.label, value.clone())
        } else {
            let (new_lastcnt, new_serial) = serial.expect("serial parsed above");
            let old = OwnedTerm::tuple(vec![
                OwnedTerm::Int(current.lastcnt as i64),
                OwnedTerm::Int(current.serial as i64),
            ]);
            current.lastcnt = new_lastcnt;
            current.serial = new_serial;
            self.clock = new_serial;
            self.lastcnt = new_lastcnt;
            old
        })
    }
}

/// `new_seq_trace_token(p, ensure_new_heap)`: a process without a token gets
/// `{0, 0, 0, Self, LastCnt}` on its heap; with `ensure_new_heap`, a token below
/// `high_water` is first copied to the young heap, so a boxed label stored into it never
/// points from a mature tuple to younger data.
// Port of erts/emulator/beam/erl_bif_trace.c (new_seq_trace_token), OTP-29.1.1.
fn new_seq_trace_token(process: &mut Process, pid: Pid, ensure_new_heap: bool) -> Term {
    let token = token_of(process);
    let token = if token == Term::NIL {
        let lastcnt = make_small(process.heap.abi.seq_trace_lastcnt);
        let zero = make_small(0);
        let from = pid.to_term().expect("a local process has an internal pid");
        TermBuilder::new(&mut process.heap)
            .tuple(&[zero, zero, zero, from, lastcnt])
            .expect("a token tuple fits HAlloc")
    } else if ensure_new_heap {
        let address = (token.tagged_word() & !3) as usize;
        let young = process.heap.abi.high_water as usize <= address
            && address < process.heap.abi.hend as usize;
        if young {
            token
        } else {
            let elements: Vec<Term> = t_tuple(token).elements().collect();
            TermBuilder::new(&mut process.heap)
                .tuple(&elements)
                .expect("a token tuple fits HAlloc")
        }
    } else {
        token
    };
    process.heap.abi.seq_trace_token = token;
    token
}

/// `seq_trace:set_token/2`: `erts_seq_trace(p, Item, Value, 1)`.
// Port of erts/emulator/beam/erl_bif_trace.c:3035-3131 (erts_seq_trace), OTP-29.1.1.
pub(crate) fn set_component(
    process: &mut Process,
    pid: Pid,
    component: Term,
    value: Term,
) -> Result<Term, VmError> {
    let name = component
        .as_atom()
        .and_then(|atom| arinsal_term::global_atoms().text(atom))
        .ok_or_else(badarg)?;
    let true_ = Term::atom(arinsal_term::atoms::TRUE);
    let false_ = Term::atom(arinsal_term::atoms::FALSE);
    if let Some(bit) = flag_bit(name)
        && (value == true_ || value == false_)
    {
        let token = t_tuple(new_seq_trace_token(process, pid, false));
        let flags = token
            .get(T_FLAGS)
            .and_then(Term::as_small)
            .expect("token flags") as u64;
        let old = if flags & bit != 0 { true_ } else { false_ };
        let flags = if value == true_ {
            flags | bit
        } else {
            flags & !bit
        };
        token.set(T_FLAGS, make_small(flags));
        return Ok(old);
    }
    match name {
        "label" => {
            let token = t_tuple(new_seq_trace_token(process, pid, !value.is_immed()));
            let old = token.get(T_LABEL).expect("token label");
            token.set(T_LABEL, value);
            Ok(old)
        }
        "serial" => {
            let (lastcnt, serial) = Tuple::try_from(value)
                .ok()
                .filter(|tuple| tuple.arity() == 2)
                .and_then(|tuple| {
                    let lastcnt = tuple.get(0)?;
                    let serial = tuple.get(1)?;
                    (lastcnt.as_small().is_some() && serial.as_small().is_some())
                        .then_some((lastcnt, serial))
                })
                .ok_or_else(badarg)?;
            let token = new_seq_trace_token(process, pid, false);
            let old = TermBuilder::new(&mut process.heap)
                .tuple(&[t_elem(token, T_LASTCNT), t_elem(token, T_SERIAL)])
                .map_err(|e| VmError::Unsupported(format!("seq serial: {e:?}")))?;
            let tuple = t_tuple(token);
            tuple.set(T_LASTCNT, lastcnt);
            tuple.set(T_SERIAL, serial);
            process.heap.abi.seq_trace_clock = serial.as_small().expect("small serial") as u64;
            process.heap.abi.seq_trace_lastcnt = lastcnt.as_small().expect("small lastcnt") as u64;
            Ok(old)
        }
        _ => Err(badarg()),
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:3109-3125 (erts_seq_trace,
// sequential_trace_token), OTP-29.1.1.
pub(crate) fn set_token_value(
    process: &mut Process,
    _pid: Pid,
    value: Term,
) -> Result<Term, VmError> {
    if value != Term::NIL {
        return Err(badarg());
    }
    Ok(std::mem::replace(
        &mut process.heap.abi.seq_trace_token,
        Term::NIL,
    ))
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
pub(crate) fn info(process: &mut Process, _pid: Pid, component: Term) -> Result<Term, VmError> {
    let name = component
        .as_atom()
        .and_then(|atom| arinsal_term::global_atoms().text(atom))
        .ok_or_else(badarg)?;
    let bit = flag_bit(name);
    let token = token_of(process);
    let true_ = Term::atom(arinsal_term::atoms::TRUE);
    let false_ = Term::atom(arinsal_term::atoms::FALSE);
    let value = if token == Term::NIL {
        if bit.is_some() || name == "spawn" {
            false_
        } else if matches!(name, "label" | "serial") {
            return Ok(Term::NIL);
        } else {
            return Err(badarg());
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
        TermBuilder::new(&mut process.heap)
            .tuple(&[t_elem(token, T_LASTCNT), t_elem(token, T_SERIAL)])
            .map_err(|e| VmError::Unsupported(format!("seq info serial: {e:?}")))?
    } else {
        return Err(badarg());
    };
    TermBuilder::new(&mut process.heap)
        .tuple(&[component, value])
        .map_err(|e| VmError::Unsupported(format!("seq info tuple: {e:?}")))
}

// Port of erts/emulator/beam/erl_bif_trace.c:3229-3258 (seq_trace_print), OTP-29.1.1.
pub(crate) fn print(
    process: &mut Process,
    pid: Pid,
    label: Option<Term>,
    message: Term,
) -> Result<Term, VmError> {
    let token = token_of(process);
    if token == Term::NIL {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    if let Some(label) = label
        && !arinsal_term::exact_eq(label, t_elem(token, T_LABEL))
    {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    let msg = to_owned(message).map_err(|_| badarg())?;
    update_serial(process, pid);
    emit(
        process,
        None,
        pid,
        token_of(process),
        SeqEvent {
            kind: "print",
            receiver: OwnedTerm::Nil,
            info: msg,
        },
    );
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_difftest::{CallResult, RefErl};

    #[test]
    fn seq_trace_label_flags_and_serial_are_mutable() {
        let mut process = Process::new(crate::boot::test_runtime());
        let pid = Pid::new(8101, 1);
        let label = Term::small(99).unwrap();
        set_component(
            &mut process,
            pid,
            Term::atom(arinsal_term::atoms::LABEL),
            label,
        )
        .unwrap();
        set_component(
            &mut process,
            pid,
            Term::atom(arinsal_term::atoms::SEND),
            Term::atom(arinsal_term::atoms::TRUE),
        )
        .unwrap();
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
        vm.load_bytes(&beam).unwrap();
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
        vm.load_bytes(&beam).unwrap();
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
        vm.load_bytes(&beam).unwrap();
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
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("seq_trace_sensitive_exit", "run", &[], 2)
            .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }
}
