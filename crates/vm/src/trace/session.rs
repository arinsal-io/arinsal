//! A trace session: its state, the global session list, creation, destruction by the system
//! cleaner, and lookup by term.
//!
//! Port of erts/emulator/beam/erl_trace.h (ErtsTraceSession) and erl_bif_trace.c
//! (erts_trace_session_init, trace_session_create, trace_session_destroy, term_to_session,
//! erts_trace_cleaner_check_0, handle_trace_clean_rpc, tracer_session_destructor), OTP-29.1.1.

use super::flags::F_SENSITIVE;
use super::new_tracing::NewTracing;
use super::raw::{self, ErtsTracer};
use super::tracee_refs::same_trace_session;
use crate::Process;
use crate::natives::erl_bif_trace::{
    ERTS_TRACE_CLEANER, ERTS_TRACE_CLEANER_LISTS, erts_trace_session_0,
    erts_trace_session_list_lock,
};
use arinsal_term::{Atom, Term, atoms, global_atoms};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};

/// One trace session: the payload of its magic binary, linked in the session list and named by
/// tracee refs. `erts_trace_session_0` is a static.
// Port of erts/emulator/beam/erl_trace.h:96-130 (ErtsTraceSession), OTP-29.1.1.
pub(crate) struct ErtsTraceSession {
    pub(super) links: raw::SessionLinks,
    pub(super) state: AtomicU32,
    /// The destructor has handed this ALIVE session to `trace_session_destroy_aux`.
    pub(super) destroy_pending: AtomicBool,
    /// Set at creation, cleared by `trace_session_destroy`; read without a lock.
    pub(super) tracer: raw::AtomicErtsTracer,
    pub(super) name_atom: arinsal_term::Atom,
    pub(super) weak_id: AtomicI64,
    pub(super) send_tracing: raw::TracingEvents,
    pub(super) receive_tracing: raw::TracingEvents,
    pub(crate) on_load: raw::OnLoadFields,
    pub(super) new_procs: NewTracing,
    pub(super) new_ports: NewTracing,
    pub(crate) system_monitor: crate::erl_trace::system_monitor::SystemMonitor,
}

pub(super) const TRACE_SESSION_ALIVE: u32 = 0;
pub(super) const TRACE_SESSION_CLEARING: u32 = 1;
const TRACE_SESSION_DEAD: u32 = 2;

/// `sizeof(ErtsTraceSession)` of erts on 64-bit targets, the size its magic binary is charged
/// with.
const ERTS_TRACE_SESSION_SIZE: usize = 248;

impl ErtsTraceSession {
    /// `session->name_atom`.
    pub(crate) fn name_atom(&self) -> Atom {
        self.name_atom
    }

    /// `session->new_procs_trace_flags`.
    pub(crate) fn new_procs_trace_flags(&self) -> u64 {
        self.new_procs.flags()
    }

    /// `session->new_ports_trace_flags`.
    pub(crate) fn new_ports_trace_flags(&self) -> u64 {
        self.new_ports.flags()
    }

    /// The stable weak id stored in per-process system monitor records.
    #[inline]
    pub(crate) fn weak_id(&self) -> i64 {
        self.weak_id.load(Ordering::Relaxed)
    }

    /// `session->tracer`: the tracer word, nil without a session tracer.
    pub(crate) fn tracer(&self) -> Term {
        self.tracer.load()
    }

    // Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_session_init), OTP-29.1.1. The
    // weak id of a dynamic session is set when it is linked.
    const fn init(
        tracer: raw::AtomicErtsTracer,
        name_atom: arinsal_term::Atom,
        weak_id: i64,
    ) -> Self {
        Self {
            links: raw::SessionLinks::new(),
            state: AtomicU32::new(TRACE_SESSION_ALIVE),
            destroy_pending: AtomicBool::new(false),
            tracer,
            name_atom,
            weak_id: AtomicI64::new(weak_id),
            send_tracing: raw::TracingEvents::new(),
            receive_tracing: raw::TracingEvents::new(),
            on_load: raw::OnLoadFields::new(),
            new_procs: NewTracing::new(),
            new_ports: NewTracing::new(),
            system_monitor: crate::erl_trace::system_monitor::SystemMonitor::new(),
        }
    }

    /// `erts_trace_session_0`, the session of the `erlang:trace*` BIFs.
    pub(crate) const fn legacy() -> Self {
        Self::init(raw::AtomicErtsTracer::nil(), atoms::LEGACY, -1)
    }

    #[inline]
    pub(super) fn is_legacy(&self) -> bool {
        self.weak_id() < 0
    }

    pub(crate) fn key(&self) -> u64 {
        Self::key_of_weak_id(self.weak_id())
    }

    /// The key of the session with `weak_id` (the legacy session has -1).
    pub(crate) fn key_of_weak_id(weak_id: i64) -> u64 {
        if weak_id < 0 { 0 } else { weak_id as u64 + 1 }
    }

    /// The weak id a [`key`](Self::key) was made from.
    pub(crate) fn weak_id_of_key(key: u64) -> i64 {
        key as i64 - 1
    }
}

/// `for (s = &erts_trace_session_0; s; s = s->next)` under `erts_trace_session_list_lock` held
/// for read.
// Port of erts/emulator/beam/erl_process.c:12669-12682 (erl_create_process) and
// erl_bif_trace.c:217-235 (term_to_session), OTP-29.1.1.
pub(crate) fn walk_sessions(f: impl for<'a> FnMut(&'a ErtsTraceSession) -> bool) {
    erts_trace_session_list_lock().walk(erts_trace_session_0(), f);
}

/// A retained trace session identified by its session key.
pub(crate) fn session_object(session: u64) -> Option<raw::SessionRef> {
    if session == 0 {
        return Some(raw::reference(erts_trace_session_0()));
    }
    find_session(|entry| entry.key() == session)
}

/// Add a cleared session to `erts_trace_cleaner_wait_list` and wake the system cleaner.
// Port of erts/emulator/beam/erl_bif_trace.c:553-599 (smp_bp_finisher and
// send_trace_cleaner_notification), OTP-29.1.1.
pub(crate) fn finish_destroy_session(session: &raw::SessionRef) {
    ERTS_TRACE_CLEANER_LISTS.push_wait(session);
    let cleaner = ERTS_TRACE_CLEANER.get().expect("trace cleaner is running");
    let notify = global_atoms().intern("notify").expect("trace cleaner atom");
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    crate::erts_queue_message(
        cleaner,
        0,
        crate::erts_alloc_message(0),
        Term::atom(notify),
        from,
        None,
    );
}

/// Release the previous cleaner round, then take the sessions that finished breakpoint clearing.
// Port of erts/emulator/beam/erl_bif_trace.c:605-646 (erts_trace_cleaner_check_0), OTP-29.1.1.
pub(crate) fn trace_cleaner_check() -> bool {
    ERTS_TRACE_CLEANER_LISTS
        .advance_round(|session| session.state.store(TRACE_SESSION_DEAD, Ordering::Release))
}

/// Remove refs of the sessions in the active cleaner round from its current process and ack it.
// Port of erts/emulator/beam/erl_bif_trace.c:680-729 (handle_trace_clean_rpc), OTP-29.1.1.
pub(crate) fn handle_trace_clean_rpc(
    c_p: *mut Process,
    _arg: Option<crate::process::RpcArg>,
    reds: Option<&mut i32>,
    _heap: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p.cast());
    ERTS_TRACE_CLEANER_LISTS.walk_do(|current| {
        p.process().change_own_tracee(F_SENSITIVE, |refs| {
            refs.retain(|reference| !same_trace_session(reference, current));
        });
    });
    let cleaner = ERTS_TRACE_CLEANER.get().expect("trace cleaner is running");
    let pid = Term::from(p.pid());
    let mut mp = crate::erts_alloc_message(0);
    mp.message_words_mut()
        .set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
    crate::erts_queue_proc_message(p.process(), cleaner, 0, mp, pid, None);
    *reds.expect("trace-clean RPC counts reductions") = 0;
    Term::NIL
}

/// The first session in the global list that satisfies `test`.
fn find_session(test: impl Fn(&ErtsTraceSession) -> bool) -> Option<raw::SessionRef> {
    erts_trace_session_list_lock().find(erts_trace_session_0(), test)
}

/// A new session in a magic binary, linked into the session list.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_session_create, erts_trace_session_init),
// OTP-29.1.1.
pub(crate) fn create_session(
    name: arinsal_term::Atom,
    tracer: ErtsTracer,
) -> (arinsal_term::MagicBin, i64) {
    let mut refn = [0; 3];
    crate::unique::erts_make_magic_ref_in_array(&mut refn);
    let bin = arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        ErtsTraceSession::init(raw::AtomicErtsTracer::new(tracer), name, 0),
        ERTS_TRACE_SESSION_SIZE,
        refn,
    );
    let session = bin
        .downcast_ref::<ErtsTraceSession>()
        .expect("a trace session binary");
    erts_trace_session_list_lock().insert_after_head(erts_trace_session_0(), session);
    let weak_id = session.weak_id();
    (bin, weak_id)
}

/// `session->tracer` of the session with key `session`.
pub(crate) fn session_tracer(session: u64) -> Option<Term> {
    session_object(session).map(|session| session.get().tracer())
}

/// Resolve a weak or strong trace session term and retain the session.
// Port of erts/emulator/beam/erl_bif_trace.c:201-265 (term_to_session), OTP-29.1.1.
pub(crate) fn term_to_session(term: Term, allow_dead: bool) -> Option<raw::SessionRef> {
    let (2, [first, second]) = crate::natives::raw::tuple_prefix::<2>(term)? else {
        return None;
    };
    if let (Some(name), Some(id)) = (first.as_atom(), second.as_small()) {
        return find_session(|session| {
            !session.is_legacy() && session.name_atom == name && session.weak_id() == id
        })
        .filter(|session| allow_dead || session.is_alive());
    }
    let (2, [name, id]) = crate::natives::raw::tuple_prefix::<2>(second)? else {
        return None;
    };
    first.with_magic_payload::<ErtsTraceSession, _>(|session| {
        if name.as_atom() != Some(session.name_atom)
            || id.as_small() != Some(session.weak_id())
            || (!allow_dead && session.state.load(Ordering::Acquire) != TRACE_SESSION_ALIVE)
        {
            return None;
        }
        Some(raw::reference(session))
    })?
}

/// Mark a session CLEARING and remove its owned tracer state before staged pattern removal.
// Port of erts/emulator/beam/erl_bif_trace.c:1352-1380 (trace_session_destroy), OTP-29.1.1.
pub(crate) fn begin_destroy_session(session: &ErtsTraceSession) -> bool {
    if session
        .state
        .compare_exchange(
            TRACE_SESSION_ALIVE,
            TRACE_SESSION_CLEARING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return false;
    }
    erts_trace_session_list_lock().remove(session);
    // `ERTS_TRACER_CLEAR`: the session is unlinked and this is its only writer.
    for tracer in [
        &session.tracer,
        &session.new_procs.tracer,
        &session.new_ports.tracer,
    ] {
        tracer.clear(tracer.load());
    }
    // `clear_on_load_trace_pattern`.
    session
        .on_load
        .with_mut(|on_load| *on_load = crate::trace_bp::OnLoadPattern::off());
    true
}

/// The count of the magic binary of `session` reached zero. Returns whether the session can be
/// freed now: a live session is first destroyed by aux work.
// Port of erts/emulator/beam/erl_bif_trace.c (tracer_session_destructor), OTP-29.1.1.
pub(super) fn tracer_session_destructor(session: &ErtsTraceSession) -> bool {
    match session.state.load(Ordering::Acquire) {
        TRACE_SESSION_ALIVE => {
            // A tracee can count and release the session again before the aux job has counted it.
            // Never reset: a thread that released it so may get here only after the job ran.
            if !session.destroy_pending.swap(true, Ordering::AcqRel) {
                crate::natives::erl_bif_trace::schedule_trace_session_destroy_aux(session);
            }
            false
        }
        TRACE_SESSION_DEAD => true,
        // The cleaner counted the session before it began, so this count was zero before that. The
        // session is DEAD, and the count zero again, only after this thread has made progress.
        TRACE_SESSION_CLEARING => false,
        _ => unreachable!("trace session state is valid"),
    }
}
