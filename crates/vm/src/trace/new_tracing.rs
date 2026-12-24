//! What new processes and ports are traced with (`erlang:trace(new, ...)`), and the tracer
//! references a spawned child inherits from its parent.
//!
//! Port of erts/emulator/beam/erl_trace.c (erts_change_new_p_tracing,
//! erts_change_new_procs_tracing, erts_change_new_ports_tracing, erts_get_new_proc_tracing,
//! erts_get_new_port_tracing, get_new_p_tracing), erl_process.c (erl_create_process) and io.c
//! (create_port), OTP-29.1.1.

use super::flags::{
    F_SENSITIVE, FIRST_LINK, SET_ON_FIRST_SPAWN, SET_ON_LINK, SET_ON_SPAWN, TRACEE_FLAGS,
    is_sensitive, trace_flags_word,
};
use super::raw::{self, ErtsTracer};
use super::session::{session_object, walk_sessions};
use super::start::apply_session_change;
use super::tracee_refs::{
    change_port_tracer_refs, trace_ref_session, trace_ref_session_key, tracee_refs,
};
use super::tracer_nif::{ErtsTracerOpt, call_enabled_tracer};
use crate::Process;
use crate::natives::erl_bif_trace::{ERTS_NEW_PORTS_TRACE_CNT, ERTS_NEW_PROCS_TRACE_CNT};
use arinsal_term::{Term, atoms};
use std::sync::atomic::{AtomicU64, Ordering};

/// `new_procs_trace_flags` / `new_procs_tracer` (or the ports pair) of an `ErtsTraceSession`,
/// changed under `sys_trace_rwmtx`.
pub(super) struct NewTracing {
    flags: AtomicU64,
    pub(super) tracer: raw::AtomicErtsTracer,
}

impl NewTracing {
    pub(super) const fn new() -> Self {
        Self {
            flags: AtomicU64::new(0),
            tracer: raw::AtomicErtsTracer::nil(),
        }
    }

    pub(super) fn flags(&self) -> u64 {
        self.flags.load(Ordering::Relaxed)
    }
}

/// The tracer of `default` when `get_new_p_tracing` has to drop it: it no longer wants to
/// trace. Flags left without a tracer are dropped at once.
// Port of erts/emulator/beam/erl_trace.c (get_new_p_tracing), OTP-29.1.1.
fn new_p_tracer_to_drop(default: &NewTracing) -> Option<Term> {
    if default.flags() & TRACEE_FLAGS == 0 {
        default.tracer.clear(default.tracer.load());
    }
    let tracer = default.tracer.load();
    if tracer == Term::NIL {
        default.flags.fetch_and(!TRACEE_FLAGS, Ordering::Relaxed);
        return None;
    }
    let status = call_enabled_tracer(
        tracer,
        None,
        ErtsTracerOpt::Enabled,
        Term::atom(atoms::TRACE_STATUS),
        Term::atom(atoms::UNDEFINED),
    );
    (status != Term::atom(atoms::TRACE)).then_some(tracer)
}

/// Drop `gone` from `default` unless someone else changed it before the write lock was taken.
// Port of erts/emulator/beam/erl_trace.c (get_new_p_tracing), OTP-29.1.1.
fn drop_new_p_tracer(default: &NewTracing, gone: Term) {
    if default.tracer.load() == gone {
        default.flags.fetch_and(!TRACEE_FLAGS, Ordering::Relaxed);
        default.tracer.clear(gone);
    }
}

/// `erts_change_new_procs_tracing` / `erts_change_new_ports_tracing`: `cnt` counts the
/// sessions whose new-process (or new-port) tracer is not nil. The tracer is replaced also when
/// turning flags off, where a nil tracer drops all of them.
// Port of erts/emulator/beam/erl_trace.c (erts_change_new_p_tracing,
// erts_change_new_procs_tracing, erts_change_new_ports_tracing), OTP-29.1.1.
fn change_new_p_tracing(
    cnt: &AtomicU64,
    default: &NewTracing,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
) {
    crate::erl_trace::with_sys_trace_rwlock(|| {
        let was_tracer = default.tracer.load();
        if how_on {
            default.flags.fetch_or(flags, Ordering::Relaxed);
        } else {
            default.flags.fetch_and(!flags, Ordering::Relaxed);
        }
        default.tracer.update(tracer.word());
        if let Some(gone) = new_p_tracer_to_drop(default) {
            drop_new_p_tracer(default, gone);
        }
        let now = default.tracer.load();
        if now != was_tracer {
            if was_tracer == Term::NIL {
                cnt.fetch_add(1, Ordering::Relaxed);
            } else if now == Term::NIL {
                cnt.fetch_sub(1, Ordering::Relaxed);
            }
        }
    });
}

/// `erts_get_new_proc_tracing` / `erts_get_new_port_tracing`: the flags and a copy of the
/// tracer; a tracer that no longer exists is dropped from the session.
// Port of erts/emulator/beam/erl_trace.c (erts_get_new_proc_tracing,
// erts_get_new_port_tracing, get_new_p_tracing), OTP-29.1.1.
pub(super) fn get_new_p_tracing(default: &NewTracing) -> (u64, ErtsTracer) {
    let copy = || (default.flags(), ErtsTracer::new(default.tracer.load()));
    let found = crate::erl_trace::with_sys_trace_rlock(|| match new_p_tracer_to_drop(default) {
        Some(gone) => Err(gone),
        None => Ok(copy()),
    });
    found.unwrap_or_else(|gone| {
        // Only a read lock was held: take the write lock to drop the tracer.
        crate::erl_trace::with_sys_trace_rwlock(|| drop_new_p_tracer(default, gone));
        crate::erl_trace::with_sys_trace_rlock(copy)
    })
}

/// `erts_change_new_ports_tracing`.
// Port of erts/emulator/beam/erl_trace.c:584-607, OTP-29.1.1.
pub(crate) fn configure_new_ports(
    session: &raw::SessionRef,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
) {
    change_new_p_tracing(
        &ERTS_NEW_PORTS_TRACE_CNT,
        &session.get().new_ports,
        how_on,
        flags,
        tracer,
    );
}

/// Apply the session defaults to a newly registered port.
// Port of erts/emulator/beam/io.c (create_port: erts_get_new_port_tracing, new_tracer_ref),
// OTP-29.1.1.
/// The caller holds the new port's lock (`create_port` returns it locked).
pub(crate) fn port_opened(port: &crate::port::Port) {
    // io.c:422: `if (erts_refc_read(&erts_new_ports_trace_cnt, 0))`.
    if ERTS_NEW_PORTS_TRACE_CNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    change_port_tracer_refs(port, |refs| {
        walk_sessions(|session| {
            let (flags, tracer) = get_new_p_tracing(&session.new_ports);
            if flags != 0 {
                refs.insert(trace_ref_session(session), flags, tracer);
            }
            true
        });
    });
}

/// The new-port trace flags and tracer of `session` for `trace_info(new_ports, _)`.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_tracee, am_new_ports), OTP-29.1.1.
pub(crate) fn new_port_tracing(session: u64) -> (u64, ErtsTracer) {
    session_object(session).map_or((0, ErtsTracer::nil()), |session| {
        get_new_p_tracing(&session.get().new_ports)
    })
}

// Port of erts/emulator/beam/erl_trace.c:559-582, OTP-29.1.1.
pub(crate) fn configure_new_processes(
    session: &raw::SessionRef,
    how_on: bool,
    flags: u64,
    tracer: &ErtsTracer,
) {
    change_new_p_tracing(
        &ERTS_NEW_PROCS_TRACE_CNT,
        &session.get().new_procs,
        how_on,
        flags,
        tracer,
    );
}

/// The new-process trace flags and tracer of `session` for `trace_info(new_processes, _)`.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_tracee, am_new_processes),
// OTP-29.1.1.
pub(crate) fn new_process_tracing(session: u64) -> (u64, ErtsTracer) {
    session_object(session).map_or((0, ErtsTracer::nil()), |session| {
        get_new_p_tracing(&session.get().new_procs)
    })
}

/// The child's tracer refs, set in `erl_create_process` before the child can run and before
/// the `spawn` / `spawned` events: first the new-process defaults of every session, then the
/// parent's set-on-spawn / set-on-link refs, which replace a same-session default. A sensitive
/// parent passes nothing on (`ERTS_IS_P_TRACED(parent)` is false).
// Port of erts/emulator/beam/erl_process.c:12666-12719 (erl_create_process:
// erts_get_new_proc_tracing, new_tracer_ref, get_tracer_ref, erts_tracer_update), OTP-29.1.1.
pub(crate) fn erl_create_process_tracer_refs(
    parent: &Process,
    spawned: &mut crate::SpawnedProcess,
    linked: bool,
) {
    // erl_process.c:12669: the session list is walked only when some session has a tracer for
    // new processes (`erts_new_procs_trace_cnt`).
    let walk_new_procs = ERTS_NEW_PROCS_TRACE_CNT.load(Ordering::Relaxed) != 0;
    if !walk_new_procs && trace_flags_word(parent) == 0 {
        return;
    }
    let entries = if is_sensitive(parent) {
        Vec::new()
    } else {
        tracee_refs(parent)
    };
    // The parent's `set_on_first_*` flags are consumed as the child inherits them.
    let mut inherited = Vec::new();
    for tracer_ref in entries {
        let flags = tracer_ref.flags;
        let inherits_spawn = flags & (SET_ON_SPAWN | SET_ON_FIRST_SPAWN) != 0;
        let inherits_link = linked && flags & (SET_ON_LINK | FIRST_LINK) != 0;
        if !inherits_spawn && !inherits_link {
            continue;
        }
        let mut child_flags = flags;
        let mut clear_parent = 0;
        if flags & SET_ON_FIRST_SPAWN != 0 {
            child_flags &= !(SET_ON_SPAWN | SET_ON_FIRST_SPAWN);
            clear_parent |= SET_ON_SPAWN | SET_ON_FIRST_SPAWN;
        }
        if linked && flags & FIRST_LINK != 0 {
            child_flags &= !(SET_ON_LINK | FIRST_LINK);
            clear_parent |= SET_ON_LINK | FIRST_LINK;
        }
        if clear_parent != 0 {
            // `p_ref->flags &= ~...` on the parent's own reference.
            parent.change_own_tracee(F_SENSITIVE, |refs| {
                apply_session_change(
                    refs,
                    tracer_ref.session.get(),
                    false,
                    clear_parent,
                    &tracer_ref.tracer,
                )
            });
        }
        inherited.push((
            trace_ref_session_key(&tracer_ref),
            raw::SessionPointer::from_ref(tracer_ref.session.get()),
            child_flags,
            tracer_ref.tracer,
        ));
    }
    // The child's refs are written in place, under the locks its creator holds; the parent's
    // trace flags replace a same-session new-process default.
    spawned.erts_change_tracee::<_>(F_SENSITIVE, |refs| {
        if walk_new_procs {
            walk_sessions(|session| {
                let (flags, tracer) = get_new_p_tracing(&session.new_procs);
                if flags != 0 {
                    refs.insert(trace_ref_session(session), flags, tracer);
                }
                true
            });
        }
        for (session_key, session, flags, tracer) in inherited {
            refs.retain(|r| r.session.key() != session_key);
            if flags != 0 {
                refs.insert(session, flags, tracer);
            }
        }
    });
}
