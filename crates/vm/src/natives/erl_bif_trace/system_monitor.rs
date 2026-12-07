//! Port of erts/emulator/beam/erl_bif_trace.c (system_monitor_get, system_monitor_make_list,
//! system_monitor), OTP-29.1.1.

use super::{SessionRef, badarg, erts_trace_session_0};
use crate::erl_trace::system_monitor::{LARGE_HEAP, LONG_GC, LONG_MSGQ, LONG_SCHEDULE, Settings};
use crate::process::ErtsSchedulerData;
use crate::trace::{ErtsTraceSession, raw::reference, term_to_session, tracer_pid};
use crate::{ERTS_PROC_LOCK_MAIN, Pid, erts_pid2proc};
use arinsal_term::raw::Cons;
use arinsal_term::{HeapReservation, Term, TermBuilder, TermKind, atoms};

/// The session of a `system_monitor` argument; `None` is the `BADARG` of the BIF.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_internal_system_monitor_1/3), OTP-29.1.1.
pub(super) fn resolve(term: Term) -> Option<SessionRef> {
    if term == Term::atom(atoms::LEGACY) {
        Some(reference(erts_trace_session_0()))
    } else {
        term_to_session(term, false)
    }
}

pub(super) fn get(p: &mut crate::CP<'_>, session: &ErtsTraceSession) -> Term {
    let receiver = session.system_monitor.receiver();
    if receiver == Term::NIL {
        return Term::atom(atoms::UNDEFINED);
    }
    make_result(p, session, receiver)
}

// Port of erl_bif_trace.c (system_monitor_make_list), OTP-29.1.1.
pub(super) fn make_result(p: &mut crate::CP<'_>, session: &ErtsTraceSession, tag: Term) -> Term {
    let settings = session.system_monitor.settings();
    let uint_words = |value| 2 * usize::from(value > arinsal_term::MAX_SMALL as u64);
    let mut words =
        3 + 2 * usize::from(settings.busy_port) + 2 * usize::from(settings.busy_dist_port);
    if settings.long_msgq_off >= 0 {
        words +=
            8 + uint_words(settings.long_msgq_off as u64) + uint_words(settings.limits[LONG_MSGQ]);
    }
    for limit in &settings.limits[..LONG_MSGQ] {
        if *limit != 0 {
            words += 5 + uint_words(*limit);
        }
    }
    let mut list = Term::NIL;
    let mut heap = HeapReservation::new(p.heap_mut(), words);
    let mut builder = TermBuilder::new(&mut heap);
    if settings.long_msgq_off >= 0 {
        let off = builder.int_from_u64(settings.long_msgq_off as u64);
        let on = builder.int_from_u64(settings.limits[LONG_MSGQ]);
        let pair = builder.tuple2(off, on);
        let option = builder.tuple2(Term::atom(atoms::LONG_MESSAGE_QUEUE), pair);
        list = builder.cons(option, list);
    }
    for (index, atom) in [
        (LONG_GC, atoms::LONG_GC),
        (LONG_SCHEDULE, atoms::LONG_SCHEDULE),
        (LARGE_HEAP, atoms::LARGE_HEAP),
    ] {
        let limit = settings.limits[index];
        if limit != 0 {
            let limit = builder.int_from_u64(limit);
            let option = builder.tuple2(Term::atom(atom), limit);
            list = builder.cons(option, list);
        }
    }
    if settings.busy_port {
        list = builder.cons(Term::atom(atoms::BUSY_PORT), list);
    }
    if settings.busy_dist_port {
        list = builder.cons(Term::atom(atoms::BUSY_DIST_PORT), list);
    }
    builder.tuple2(tag, list)
}

fn term_to_limit(term: Term, min: u64) -> Option<u64> {
    if term == Term::atom(atoms::FALSE) {
        Some(0)
    } else {
        arinsal_arith::big::term_to_uint(term).map(|limit| limit.max(min))
    }
}

fn term_to_boolean(term: Term) -> Option<bool> {
    match term.as_atom()? {
        atoms::TRUE => Some(true),
        atoms::FALSE => Some(false),
        _ => None,
    }
}

fn apply_option(want: &mut Settings, term: Term) -> Option<()> {
    let (name, value) = match term.as_atom() {
        Some(name) => (name, Term::atom(atoms::TRUE)),
        None => {
            let (2, [name, value]) = super::super::raw::tuple_prefix::<2>(term)? else {
                return None;
            };
            (name.as_atom()?, value)
        }
    };
    match name {
        atoms::LONG_GC => want.limits[LONG_GC] = term_to_limit(value, 1)?,
        atoms::LONG_SCHEDULE => want.limits[LONG_SCHEDULE] = term_to_limit(value, 1)?,
        atoms::LARGE_HEAP => want.limits[LARGE_HEAP] = term_to_limit(value, 16_384)?,
        atoms::LONG_MESSAGE_QUEUE => {
            if value == Term::atom(atoms::FALSE) {
                want.limits[LONG_MSGQ] = 0;
                want.long_msgq_off = -1;
            } else {
                let (2, [off, on]) = super::super::raw::tuple_prefix::<2>(value)? else {
                    return None;
                };
                let off = arinsal_arith::big::term_to_uint(off)?;
                let on = term_to_limit(on, 0)?;
                if off >= on {
                    return None;
                }
                want.long_msgq_off = i64::try_from(off).ok()?;
                want.limits[LONG_MSGQ] = on;
            }
        }
        atoms::BUSY_PORT => want.busy_port = term_to_boolean(value)?,
        atoms::BUSY_DIST_PORT => want.busy_dist_port = term_to_boolean(value)?,
        _ => return None,
    }
    Some(())
}

// Port of erl_bif_trace.c (system_monitor), OTP-29.1.1.
pub(super) fn set(
    p: &mut crate::CP<'_>,
    esdp: &ErtsSchedulerData,
    session: &ErtsTraceSession,
    receiver: Term,
    mut list: Term,
) -> Term {
    if !matches!(list.classify(), TermKind::List | TermKind::Nil) {
        return badarg(p);
    }
    let system_tracer = session.tracer();
    let tracer = match tracer_pid(system_tracer) {
        None if system_tracer != Term::NIL => return badarg(p),
        tracer => tracer,
    };
    let mut result = None;
    esdp.with_thread_progress_blocked(|| {
        result = (|| {
            let monitor = &session.system_monitor;
            let prev = monitor.settings();
            let (mut want, return_term) = if let Some(tracer) = tracer {
                if receiver != Term::atom(atoms::SESSION) {
                    return None;
                }
                (
                    Settings {
                        receiver: tracer.into(),
                        ..prev
                    },
                    Term::atom(atoms::OK),
                )
            } else {
                let receiver = if receiver == Term::atom(atoms::UNDEFINED) || list == Term::NIL {
                    list = Term::NIL;
                    Term::NIL
                } else {
                    let pid = Pid::from_term(receiver)?;
                    erts_pid2proc(esdp, p.proc_ptr(), ERTS_PROC_LOCK_MAIN, pid, 0, 0, |_| ())
                        .ok()?;
                    receiver
                };
                (
                    Settings {
                        receiver,
                        ..Settings::EMPTY
                    },
                    get(p, session),
                )
            };
            while let Ok(cell) = Cons::try_from(list) {
                apply_option(&mut want, cell.head())?;
                list = cell.tail();
            }
            if list != Term::NIL {
                return None;
            }
            monitor.replace(prev, want);
            Some(return_term)
        })();
    });
    result.unwrap_or_else(|| badarg(p))
}
