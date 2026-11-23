//! Port of erts/emulator/beam/erl_trace.c and erl_bif_trace.c sequential tracing state.
//!
//! Sequential trace tokens are carried with ordinary process messages.

use crate::process::Message;
use crate::{Process, VmError};
use arinsal_etf::OwnedTerm;
use arinsal_sched::{Pid, RunCtx};
use arinsal_term::{Term, TermBuilder, from_owned, to_owned};
use std::sync::atomic::{AtomicU64, Ordering};

const SEND: u64 = 1;
const RECEIVE: u64 = 2;
const PRINT: u64 = 4;
const TIMESTAMP: u64 = 8;
// Port of erts/emulator/beam/erl_process.h:1820-1830 (SEQ_TRACE_* flags), OTP-29.1.1.
const STRICT_MONOTONIC: u64 = 16;
const MONOTONIC: u64 = 32;

#[derive(Clone)]
/// The five-tuple `{Flags, Label, Serial, From, LastCnt}` of `SEQ_TRACE_TOKEN`
/// (erl_trace.h SEQ_TRACE_T_*), OTP-29.1.1.
pub(crate) struct Token {
    label: OwnedTerm,
    flags: u64,
    serial: u64,
    sender: OwnedTerm,
    lastcnt: u64,
    epoch: u64,
    /// Where a queued message's copy of the token lives (the words copied after the message
    /// term); `NIL` when it has none. Not part of the token's value.
    heap_ref: Term,
}

/// What a queued message says about the sequential trace token: erts keeps `NIL` for a message
/// sent by a process without a token, `am_undefined` for one from a port or another non-process
/// source, and the token tuple otherwise (ERL_MESSAGE_TOKEN).
#[derive(Default)]
pub(crate) enum SeqState {
    #[default]
    Undefined,
    Nil,
    Token(Box<Token>),
}

/// Whether receiving a message in this state touches the process's token.
#[inline(always)]
pub(crate) fn needs_receive(state: &SeqState, process: &Process) -> bool {
    match state {
        SeqState::Undefined => false,
        SeqState::Nil => has_token(process),
        SeqState::Token(_) => true,
    }
}

struct SeqEvent {
    kind: &'static str,
    sender: OwnedTerm,
    receiver: OwnedTerm,
    info: OwnedTerm,
}

#[inline(always)]
pub(crate) fn has_token(process: &Process) -> bool {
    process.seq_trace_token.is_some()
}
fn epoch() -> &'static AtomicU64 {
    static EPOCH: AtomicU64 = AtomicU64::new(0);
    &EPOCH
}
fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::BADARG,
    )))
}
/// The process's token for `process_info(Pid, sequential_trace_token)`, read without clearing
/// a stale one. Port of erts/emulator/beam/erl_bif_info.c:2140 (ERTS_PI_IX_SEQUENTIAL_TRACE_TOKEN),
/// OTP-29.1.1.
pub(crate) fn token_of(process: &Process) -> Option<Token> {
    process
        .seq_trace_token
        .as_deref()
        .filter(|token| token.epoch == epoch().load(Ordering::Relaxed))
        .cloned()
}
/// The token as the term `process_info` reports, built on `process`.
pub(crate) fn token_term_on(process: &mut Process, token: Option<&Token>) -> Result<Term, VmError> {
    token_term(process, token)
}
/// Apply a `seq_trace:reset_trace/0` that happened since the process last looked: erts clears
/// every process's token, `seq_trace_clock` and `seq_trace_lastcnt` (bif.c:5150-5170).
pub(crate) fn sync_epoch(process: &mut Process) {
    let now = epoch().load(Ordering::Relaxed);
    if process.seq_trace_epoch != now {
        process.seq_trace_epoch = now;
        process.seq_trace_token = None;
        process.seq_token_root = Term::NIL;
        process.seq_trace_clock = 0;
        process.seq_trace_lastcnt = 0;
    }
}
fn token(process: &mut Process) -> Option<Token> {
    sync_epoch(process);
    if process.seq_trace_spawn_pending {
        process.seq_trace_spawn_pending = false;
        if let (Some(pid), Some(mut token)) = (process.self_pid(), process.seq_trace_token.take()) {
            // The spawn reply the child sent (erl_process.c:12960-12965) bumped its serial.
            token.sender = pid
                .to_term()
                .and_then(|p| to_owned(p).ok())
                .unwrap_or_else(|| OwnedTerm::atom("undefined"));
            process.seq_trace_clock += 1;
            token.serial = process.seq_trace_clock;
            token.lastcnt = process.seq_trace_lastcnt;
            process.seq_trace_token = Some(token);
        }
    }
    process.seq_trace_token.as_deref().cloned()
}
fn put(process: &mut Process, value: Option<Token>) {
    if value.is_none() {
        process.seq_token_root = Term::NIL;
    }
    process.seq_trace_token = value.map(Box::new);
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
                        .as_ref()
                        .and_then(|runtime| runtime.scheduler().ok())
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

// Port of erts/emulator/beam/erl_trace.c:918-940 (seq_trace_update_serial), OTP-29.1.1.
fn update_serial(process: &mut Process, pid: Pid) -> Option<Token> {
    if tracer_enabled(process, pid) == Some(false) {
        return None;
    }
    let mut token = token(process)?;
    token.sender = pid
        .to_term()
        .and_then(|p| to_owned(p).ok())
        .unwrap_or_else(|| OwnedTerm::atom("undefined"));
    process.seq_trace_clock += 1;
    token.serial = process.seq_trace_clock;
    token.lastcnt = process.seq_trace_lastcnt;
    put(process, Some(token.clone()));
    Some(token)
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
        && value.as_port().is_none()
        && !module_state
    {
        return Err(badarg());
    }
    if let Some(pid) = Pid::from_term(value)
        && !process
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.scheduler().ok())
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

// Port of erts/emulator/beam/erl_bif_trace.c:3109-3125 (erts_seq_trace, sequential_trace_token), OTP-29.1.1.
pub(crate) fn set_token_value(
    process: &mut Process,
    _pid: Pid,
    value: Term,
) -> Result<Term, VmError> {
    if value != Term::NIL {
        return Err(badarg());
    }
    let old = token(process);
    put(process, None);
    token_term(process, old.as_ref())
}

// Port of erts/emulator/beam/erl_bif_trace.c:3133 (new_seq_trace_token), OTP-29.1.1.
fn token_term(process: &mut Process, token: Option<&Token>) -> Result<Term, VmError> {
    let Some(token) = token else {
        return Ok(Term::NIL);
    };
    token
        .build_on(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .map_err(|e| VmError::Unsupported(format!("seq token: {e:?}")))
}

impl Token {
    /// The token of a `*_TT` distribution operation: `[]` is no token, a five-tuple
    /// `{Flags, Label, Serial, From, LastCnt}` is one; anything else is not a token (the
    /// control message is invalid).
    // Port of erts/emulator/beam/dist.c (erts_net_message, `token = tuple[N]` of the *_TT
    // cases) and erl_process.h (SEQ_TRACE_T_FLAGS .. SEQ_TRACE_T_LASTCNT), OTP-29.1.1.
    pub(crate) fn from_dist(term: &OwnedTerm) -> Result<Option<Box<Token>>, ()> {
        match term {
            OwnedTerm::Nil => Ok(None),
            OwnedTerm::Tuple(fields) => match fields.as_slice() {
                [
                    OwnedTerm::Int(flags),
                    label,
                    OwnedTerm::Int(serial),
                    sender,
                    OwnedTerm::Int(lastcnt),
                ] if *flags >= 0 && *serial >= 0 && *lastcnt >= 0 => Ok(Some(Box::new(Token {
                    label: label.clone(),
                    flags: *flags as u64,
                    serial: *serial as u64,
                    sender: sender.clone(),
                    lastcnt: *lastcnt as u64,
                    epoch: epoch().load(Ordering::Relaxed),
                    heap_ref: Term::NIL,
                }))),
                _ => Err(()),
            },
            _ => Err(()),
        }
    }

    /// The five-tuple a `*_TT` control message carries.
    // Port of erts/emulator/beam/dist.c (erts_dsig_send_msg: `token` in the control tuple),
    // OTP-29.1.1.
    pub(crate) fn to_dist(&self) -> OwnedTerm {
        OwnedTerm::tuple(vec![
            OwnedTerm::Int(self.flags as i64),
            self.label.clone(),
            OwnedTerm::Int(self.serial as i64),
            self.sender.clone(),
            OwnedTerm::Int(self.lastcnt as i64),
        ])
    }

    /// `can_send_seqtrace_token(ctx, token)`: a peer without `DFLAG_BIG_SEQTRACE_LABELS`
    /// takes only labels that are small on a 32-bit emulator.
    // Port of erts/emulator/beam/dist.c (can_send_seqtrace_token), OTP-29.1.1.
    pub(crate) fn can_send_to(&self, big_labels: bool) -> bool {
        const TAG_IMMED1_SIZE: u32 = 4;
        big_labels
            || matches!(self.label, OwnedTerm::Int(label)
                if label <= i64::from(i32::MAX >> TAG_IMMED1_SIZE)
                    && label >= i64::from(i32::MIN >> TAG_IMMED1_SIZE))
    }

    /// Where the copy of this token that travels with a queued message lives.
    pub(crate) fn heap_ref(&self) -> Term {
        self.heap_ref
    }

    pub(crate) fn heap_ref_mut(&mut self) -> &mut Term {
        &mut self.heap_ref
    }

    /// The heap copy as a collection root: a `seq_trace:reset_trace/0` since the token was
    /// made cleared it (`erts_proc_sig_clear_seq_trace_tokens`), so it names nothing.
    pub(crate) fn root(&self) -> Term {
        if self.epoch == epoch().load(Ordering::Relaxed) {
            self.heap_ref
        } else {
            Term::NIL
        }
    }

    /// The five-tuple built on `heap`.
    pub(crate) fn build_on<H: arinsal_term::HeapAlloc>(
        &self,
        heap: &mut H,
    ) -> Result<Term, arinsal_term::TermError> {
        let fields = [
            OwnedTerm::Int(self.flags as i64),
            self.label.clone(),
            OwnedTerm::Int(self.serial as i64),
            self.sender.clone(),
            OwnedTerm::Int(self.lastcnt as i64),
        ];
        let mut values = Vec::with_capacity(fields.len());
        for field in &fields {
            values.push(from_owned(field, heap)?);
        }
        TermBuilder::new(heap).tuple(&values)
    }

    /// Words the token takes on a heap: `size_object` of the five-tuple a send copies along
    /// with the message.
    // Port of erts/emulator/beam/erl_message.c (erts_send_message, seq_trace_size), OTP-29.1.1.
    pub(crate) fn heap_words(&self) -> usize {
        let mut scratch = arinsal_term::VecHeap::new();
        self.build_on(&mut scratch)
            .map_or(0, arinsal_term::size_object)
    }
}

pub(crate) fn get_token_term(process: &mut Process, _pid: Pid) -> Result<Term, VmError> {
    let token = token(process);
    token_term(process, token.as_ref())
}

/// Attach the sender's current token to an ordinary message and emit its send event.
// Port of erts/emulator/beam/erl_message.c:739-757 (erts_send_message, seq trace), OTP-29.1.1.
pub(crate) fn on_send(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    pid: Pid,
    receiver: Term,
    message: Term,
) -> Option<Box<Token>> {
    let token = update_serial(process, pid)?;
    if let (Ok(receiver), Ok(message)) = (to_owned(receiver), to_owned(message)) {
        emit(
            process,
            ctx,
            pid,
            &token,
            SeqEvent {
                kind: "send",
                sender: token.sender.clone(),
                receiver,
                info: message,
            },
        );
    }
    Some(Box::new(token))
}

/// Adopt a message token at the successful receive boundary.
// Port of erts/emulator/beam/emu/msg_instrs.tab:161-203 (remove_message), OTP-29.1.1.
pub(crate) fn on_receive(
    process: &mut Process,
    ctx: Option<&mut RunCtx<'_, crate::Process>>,
    pid: Pid,
    state: SeqState,
    message: OwnedTerm,
) {
    sync_epoch(process);
    let token = match state {
        // A message from a port leaves the token alone (msg_instrs.tab:177).
        SeqState::Undefined => return,
        SeqState::Nil => {
            put(process, None);
            return;
        }
        SeqState::Token(token) => *token,
    };
    if token.epoch != epoch().load(Ordering::Relaxed) {
        put(process, None);
        return;
    }
    process.seq_trace_lastcnt = token.serial;
    process.seq_trace_clock = process.seq_trace_clock.max(token.serial);
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (beam_jit_remove_message), OTP-29.1.1:
    // SEQ_TRACE_TOKEN(c_p) becomes the message's own token tuple, no copy.
    let mut token = token;
    process.seq_token_root = std::mem::replace(&mut token.heap_ref, Term::NIL);
    put(process, Some(token.clone()));
    let receiver = pid
        .to_term()
        .and_then(|p| to_owned(p).ok())
        .unwrap_or_else(|| OwnedTerm::atom("undefined"));
    emit(
        process,
        ctx,
        pid,
        &token,
        SeqEvent {
            kind: "receive",
            sender: token.sender.clone(),
            receiver,
            info: message,
        },
    );
}

/// A link exit signal sent by an exiting process: a send of `{'EXIT', From, Reason}`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:1700-1703,1827,1844-1870
// (send_gen_exit_signal, do_seq_trace_output), OTP-29.1.1.
pub(crate) fn on_exit_signal(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    to: Pid,
    reason: Term,
) -> Option<Box<Token>> {
    let from = ctx.pid();
    let token = update_serial(process, from)?;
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
        &token,
        SeqEvent {
            kind: "send",
            sender: token.sender.clone(),
            receiver: owned(to.to_term()),
            info: message,
        },
    );
    Some(Box::new(token))
}

pub(crate) fn current_epoch() -> u64 {
    epoch().load(Ordering::Relaxed)
}

/// The parent's side of a spawn with a token: bump the parent's serial and give the child the
/// token.
// Port of erts/emulator/beam/erl_process.c:12786-12832 (erl_create_process, seq trace), OTP-29.1.1.
pub(crate) fn spawn_prepare(
    parent: &mut Process,
    parent_pid: Pid,
    child: &mut Process,
) -> Option<Token> {
    let token = update_serial(parent, parent_pid)?;
    child.seq_trace_token = Some(Box::new(token.clone()));
    // The counters behave the same way on spawning as they do on messages.
    child.seq_trace_clock = token.serial;
    child.seq_trace_lastcnt = token.serial;
    child.seq_trace_epoch = epoch().load(Ordering::Relaxed);
    child.seq_trace_spawn_pending = true;
    Some(token)
}

/// Events of a spawn: the spawn request as a message sent and received, and the reply sent.
/// A synchronous spawn also receives the reply at once. Returns the reply's token.
// Port of erts/emulator/beam/erl_process.c:12818-12832 and 12980-13003, OTP-29.1.1.
pub(crate) fn spawn_events(
    parent: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    request: &Token,
    child: Pid,
    messages: (OwnedTerm, OwnedTerm),
    synchronous: bool,
) -> Token {
    let (request_message, reply_message) = messages;
    let parent_pid = ctx.pid();
    let term_of = |pid: Pid| {
        pid.to_term()
            .and_then(|term| to_owned(term).ok())
            .unwrap_or_else(|| OwnedTerm::atom("undefined"))
    };
    for kind in ["send", "receive"] {
        emit(
            parent,
            Some(&mut *ctx),
            parent_pid,
            request,
            SeqEvent {
                kind,
                sender: request.sender.clone(),
                receiver: term_of(child),
                info: request_message.clone(),
            },
        );
    }
    let mut reply = request.clone();
    reply.sender = term_of(child);
    reply.lastcnt = request.serial;
    reply.serial = request.serial + 1;
    emit(
        parent,
        Some(&mut *ctx),
        parent_pid,
        &reply,
        SeqEvent {
            kind: "send",
            sender: reply.sender.clone(),
            receiver: term_of(parent_pid),
            info: reply_message.clone(),
        },
    );
    if synchronous {
        // The parent is updated as if it had received the reply.
        parent.seq_trace_lastcnt = reply.serial;
        parent.seq_trace_clock = reply.serial;
        emit(
            parent,
            Some(ctx),
            parent_pid,
            &reply,
            SeqEvent {
                kind: "receive",
                sender: reply.sender.clone(),
                receiver: term_of(parent_pid),
                info: reply_message,
            },
        );
    }
    reply
}

pub(crate) fn clear_all() {
    epoch().fetch_add(1, Ordering::Relaxed);
}

fn term(process: &mut Process, owned: &OwnedTerm) -> Result<Term, VmError> {
    from_owned(
        owned,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|e| VmError::Unsupported(format!("seq_trace term: {e:?}")))
}
fn emit(
    process: &mut Process,
    mut ctx: Option<&mut RunCtx<'_, crate::Process>>,
    tracee: Pid,
    token: &Token,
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
    if token.flags & flag == 0 {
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
    let Some(sender) = from_owned(&event.sender, &mut scratch).ok() else {
        return;
    };
    let Some(receiver) = from_owned(&event.receiver, &mut scratch).ok() else {
        return;
    };
    let Some(info) = from_owned(&event.info, &mut scratch).ok() else {
        return;
    };
    let serial = TermBuilder::new(&mut scratch).tuple(&[
        Term::small(token.lastcnt as i64).unwrap_or(Term::NIL),
        Term::small(token.serial as i64).unwrap_or(Term::NIL),
    ]);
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
    let Ok(label) = from_owned(&token.label, &mut scratch) else {
        return;
    };
    values[1] = label;
    if token.flags & (TIMESTAMP | STRICT_MONOTONIC | MONOTONIC) != 0 {
        let Some(timestamp) = trace_timestamp(&mut scratch, token.flags) else {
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
        if let Some(ctx) = ctx.as_deref_mut() {
            let _ = ctx.send(target_pid, message);
        } else if let (Some(runtime), Some(sender)) = (&process.runtime, process.self_pid())
            && let Ok(scheduler) = runtime.scheduler()
        {
            let _ = scheduler.send(sender, target_pid, message);
        }
    } else if target_term.as_port().is_some() {
        let _ = crate::port::trace_command(process, target_term, event);
    } else if let OwnedTerm::Tuple(parts) = &*target
        && parts.len() == 2
        && let OwnedTerm::Atom(module) = &parts[0]
        && let Some(state) = from_owned(&parts[1], &mut scratch).ok()
    {
        if let Some(ctx) = ctx {
            crate::natives::nif::refresh_hub(process, ctx);
        }
        let Some(tracee) = process.self_pid().and_then(Pid::to_term) else {
            return;
        };
        let tag = Term::atom(arinsal_term::atoms::SEQ_TRACE);
        let action = crate::natives::nif::invoke_tracer(
            process,
            module,
            "enabled",
            None,
            &[tag, state, tracee],
        );
        if action != Some(Term::atom(arinsal_term::atoms::TRACE)) {
            return;
        }
        let mut opts = Vec::new();
        if token.flags & TIMESTAMP != 0 {
            opts.push((
                Term::atom(arinsal_term::atoms::TIMESTAMP),
                Term::atom(arinsal_term::atoms::TIMESTAMP),
            ));
        } else if token.flags & STRICT_MONOTONIC != 0 {
            opts.push((
                Term::atom(arinsal_term::atoms::TIMESTAMP),
                Term::atom(arinsal_term::atoms::STRICT_MONOTONIC),
            ));
        } else if token.flags & MONOTONIC != 0 {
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
            process,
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
        let micros = arinsal_sched::erl_time_sup::next_now_micros()?;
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
        .int_from_i128(arinsal_sched::erl_time_sup::monotonic_time_nanos())
        .ok()?;
    if flags & STRICT_MONOTONIC != 0 {
        let unique = TermBuilder::new(heap)
            .int_from_i128(arinsal_sched::unique::next_unique_monotonic())
            .ok()?;
        return TermBuilder::new(heap).tuple(&[monotonic, unique]).ok();
    }
    Some(monotonic)
}

/// A working copy of a process's sequential trace state, for code that sets components
/// without the process at hand (a trace match specification's `set_seq_token`).
pub(crate) struct Local {
    token: Option<Token>,
    clock: u64,
    lastcnt: u64,
    pub(crate) changed: bool,
}

impl Local {
    pub(crate) fn of(process: &mut Process) -> Self {
        let token = token(process);
        Self {
            token,
            clock: process.seq_trace_clock,
            lastcnt: process.seq_trace_lastcnt,
            changed: false,
        }
    }

    pub(crate) fn commit(self, process: &mut Process) {
        if self.changed {
            put(process, self.token);
            process.seq_trace_clock = self.clock;
            process.seq_trace_lastcnt = self.lastcnt;
            // Port of erts/emulator/beam/erl_bif_trace.c (new_seq_trace_token), OTP-29.1.1: a
            // new token is a tuple built on the process heap.
            if let Some(token) = process.seq_trace_token.as_deref()
                && !process.seq_token_root.is_pointer()
                && let Ok(root) =
                    token.build_on(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            {
                process.seq_token_root = root;
            }
        }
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
        let current = self.token.get_or_insert_with(|| Token {
            label: OwnedTerm::Int(0),
            flags: 0,
            serial: 0,
            sender: pid
                .to_term()
                .and_then(|p| to_owned(p).ok())
                .unwrap_or(OwnedTerm::atom("undefined")),
            lastcnt,
            epoch: epoch().load(Ordering::Relaxed),
            heap_ref: Term::NIL,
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

pub(crate) fn set_component(
    process: &mut Process,
    pid: Pid,
    component: Term,
    value: Term,
) -> Result<Term, VmError> {
    let name = component
        .as_atom()
        .and_then(|atom| arinsal_term::global_atoms().text(atom))
        .ok_or_else(badarg)?
        .to_owned();
    let value = to_owned(value).map_err(|_| badarg())?;
    let mut local = Local::of(process);
    let old = local.set_component(pid, &name, &value).ok_or_else(badarg)?;
    local.commit(process);
    from_owned(
        &old,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|e| VmError::Unsupported(format!("seq token result: {e:?}")))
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
        .ok_or_else(badarg)?
        .to_owned();
    let bit = flag_bit(&name);
    let value = match token(process) {
        None if bit.is_some() || name == "spawn" => OwnedTerm::atom("false"),
        None if matches!(name.as_str(), "label" | "serial") => return Ok(Term::NIL),
        Some(t) if bit.is_some() => OwnedTerm::atom(if t.flags & bit.unwrap_or(0) != 0 {
            "true"
        } else {
            "false"
        }),
        Some(t) if name == "label" => t.label,
        Some(t) if name == "serial" => OwnedTerm::tuple(vec![
            OwnedTerm::Int(t.lastcnt as i64),
            OwnedTerm::Int(t.serial as i64),
        ]),
        _ => return Err(badarg()),
    };
    let value = from_owned(
        &value,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .map_err(|e| VmError::Unsupported(format!("seq info: {e:?}")))?;
    let key = term(process, &OwnedTerm::Atom(name))?;
    TermBuilder::new(&mut process.heap)
        .tuple(&[key, value])
        .map_err(|e| VmError::Unsupported(format!("seq info tuple: {e:?}")))
}
// Port of erts/emulator/beam/erl_bif_trace.c:3229-3258 (seq_trace_print), OTP-29.1.1.
pub(crate) fn print(
    process: &mut Process,
    pid: Pid,
    label: Option<Term>,
    message: Term,
) -> Result<Term, VmError> {
    let Some(current) = token(process) else {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    };
    if let Some(label) = label
        && to_owned(label).ok().as_ref() != Some(&current.label)
    {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    }
    let msg = to_owned(message).map_err(|_| badarg())?;
    let Some(t) = update_serial(process, pid) else {
        return Ok(Term::atom(arinsal_term::atoms::FALSE));
    };
    emit(
        process,
        None,
        pid,
        &t,
        SeqEvent {
            kind: "print",
            sender: t.sender.clone(),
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
        let mut process = Process::new();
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
        similar_asserts::assert_eq!(token(&mut process).unwrap().label, OwnedTerm::Int(99));
        similar_asserts::assert_eq!(token(&mut process).unwrap().flags & SEND != 0, true);
    }

    #[test]
    fn seq_trace_reset_clears_active_tokens() {
        let mut process = Process::new();
        let pid = Pid::new(8102, 1);
        set_component(
            &mut process,
            pid,
            Term::atom(arinsal_term::atoms::LABEL),
            Term::small(7).unwrap(),
        )
        .unwrap();
        assert!(token(&mut process).is_some());
        clear_all();
        assert!(token(&mut process).is_none());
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
