//! The trace actions of match specifications: `enable_trace`, `disable_trace`, `trace`,
//! `silent` and `caller`.
//!
//! Port of erts/emulator/beam/erl_db_util.c (matchEnableTrace, matchEnableTrace2,
//! matchDisableTrace, matchDisableTrace2, matchTrace2, matchTrace3, matchSilent, matchCaller,
//! matchCallerLine, set_tracee_flags, get_proc_tracer, set_match_trace), OTP-29.1.1.

use super::flags::{F_SENSITIVE, SILENT, TRACEE_FLAGS};
use super::raw::{self, ErtsTracer};
use super::session::{ErtsTraceSession, TRACE_SESSION_ALIVE, session_object};
use super::tracee_refs::{TracerRefs, change_tracee_locked, trace_ref_session};
use super::tracer_nif::erts_is_tracer_enabled;
use crate::natives::erl_bif_trace::{erts_trace_flag2bit, erts_trace_flags};
use crate::{Pid, Process};
use arinsal_term::Term;
use std::sync::atomic::Ordering;

/// `get_proc(c_p, .., id, ..)`: a pid, else the process registered under the name `id`. A
/// dead pid is found out when the process is locked.
// Port of erts/emulator/beam/erl_db_util.c (get_proc), OTP-29.1.1.
fn get_proc(c_p: &Process, id: Term) -> Option<Pid> {
    Pid::from_term(id).or_else(|| crate::register::whereis_proc(Some(c_p), id.as_atom()?))
}

/// `get_proc_tracer`: the session's own tracer, else the tracer of the session's ref in `refs`.
// Port of erts/emulator/beam/erl_db_util.c:223-230 (get_proc_tracer), OTP-29.1.1.
fn get_proc_tracer(session: &ErtsTraceSession, refs: &TracerRefs) -> ErtsTracer {
    let tracer = session.tracer();
    if tracer != Term::NIL {
        return ErtsTracer::new(tracer);
    }
    refs.iter()
        .find(|reference| reference.session.same(session))
        .map_or_else(ErtsTracer::nil, |reference| reference.tracer.clone())
}

/// Set the flags and tracer of the tracee's ref in `session`, creating it when enabling. A ref
/// left without flags is deleted by the locked change that publishes the summary word.
// Port of erts/emulator/beam/erl_db_util.c:182-221 (set_tracee_flags), OTP-29.1.1.
fn set_tracee_flags(
    refs: &mut TracerRefs,
    tracer: ErtsTracer,
    session: &ErtsTraceSession,
    d_flags: u64,
    e_flags: u64,
) -> bool {
    let nil = tracer.is_nil();
    if refs
        .find_mut(|reference| reference.session.same(session))
        .is_none()
    {
        if nil || e_flags == 0 {
            return false;
        }
        refs.insert(trace_ref_session(session), 0, ErtsTracer::nil());
    }
    let reference = refs
        .find_mut(|reference| reference.session.same(session))
        .expect("tracer ref of the session");
    let flags = if nil {
        reference.flags() & !TRACEE_FLAGS
    } else {
        (reference.flags() & !d_flags) | e_flags
    };
    // `ret`: true when the tracer or the flags changed.
    let changed = reference.tracer != tracer || reference.flags() != flags;
    reference.tracer = tracer;
    reference.set_flags(flags);
    changed
}

/// `matchEnableTrace`, `matchEnableTrace2`, `matchDisableTrace` and `matchDisableTrace2` of
/// `db_prog_match`: change one trace flag of `c_p`, or of `target` (a pid or registered name),
/// in the program's session while the program runs, so the tracee's next event sees it. The
/// target is locked with ALL (MAIN may be handed off for lock order, as in `get_proc`).
/// `false` is `FAIL_TERM`.
// Port of erts/emulator/beam/erl_db_util.c:2825-2880 (matchEnableTrace, matchEnableTrace2,
// matchDisableTrace, matchDisableTrace2), :182-221 (set_tracee_flags) and :223-249
// (update_tracee_flags), OTP-29.1.1.
pub(crate) fn match_enable_disable_trace(
    c_p: crate::ProcPtr,
    session: u64,
    flag: Term,
    target: Option<Term>,
    enable: bool,
) -> bool {
    let current = c_p.self_pid().expect("a traced process has a pid");
    let Some(session) = session_object(session) else {
        return false;
    };
    let session = session.get();
    let n = erts_trace_flag2bit(flag);
    if n == 0 {
        return false;
    }
    let target = match target {
        Some(target) => match get_proc(c_p.process(), target) {
            Some(target) => target,
            None => return false,
        },
        None => current,
    };
    let (d_flags, e_flags) = if enable { (0, n) } else { (n, 0) };
    change_tracee_locked(c_p, target, |refs| {
        // `get_proc_tracer(c_p, ...)` for the target of the 2-argument forms.
        let tracer = if target == current {
            get_proc_tracer(session, refs)
        } else {
            raw::with_tracee_refs(c_p.process(), |own| get_proc_tracer(session, own))
        };
        set_tracee_flags(refs, tracer, session, d_flags, e_flags);
    })
    .is_some()
}

/// `matchTrace2` and `matchTrace3` of `db_prog_match`: `Some(changed)` is `am_true`/`am_false`
/// of `set_match_trace`, `None` is `FAIL_TERM`.
// Port of erts/emulator/beam/erl_db_util.c:3023-3095 (matchTrace2, matchTrace3) and :251-264
// (set_match_trace), OTP-29.1.1.
pub(crate) fn match_trace(
    c_p: crate::ProcPtr,
    session: u64,
    (disable, enable): (Term, Term),
    target: Option<Term>,
) -> Option<bool> {
    let current = c_p.self_pid().expect("a traced process has a pid");
    let session_ref = session_object(session)?;
    let session = session_ref.get();
    let probe = c_p.process();
    // The default tracer is sampled before the target is locked.
    let mut tracer = raw::with_tracee_refs(probe, |refs| get_proc_tracer(session, refs));
    let (mut d_flags, mut e_flags) = (0, 0);
    let mut cputs = false;
    if !erts_trace_flags(session, disable, &mut d_flags, &mut tracer, &mut cputs)
        || !erts_trace_flags(session, enable, &mut e_flags, &mut tracer, &mut cputs)
        || cputs
    {
        return None;
    }
    let target = match target {
        Some(target) => get_proc(probe, target)?,
        None => current,
    };
    // Port of erts/emulator/beam/erl_db_util.c:251-264 (set_match_trace), OTP-29.1.1.
    if !tracer.is_nil()
        && session.state.load(Ordering::Acquire) == TRACE_SESSION_ALIVE
        && !target
            .to_term()
            .is_some_and(|target| erts_is_tracer_enabled(tracer.word(), target))
    {
        return None;
    }
    change_tracee_locked(c_p, target, |refs| {
        set_tracee_flags(refs, tracer, session, d_flags, e_flags)
    })
}

/// `matchSilent` of `db_prog_match`: `{silent, true | false}` sets or clears the silent flag of
/// `c_p`'s ref in the program's session; any other value changes nothing.
// Port of erts/emulator/beam/erl_db_util.c:3004-3021 (matchSilent), OTP-29.1.1.
pub(crate) fn match_silent(c_p: &Process, session: u64, value: Term) {
    if value == Term::atom(arinsal_term::atoms::TRUE) {
        set_session_silent(c_p, session, true);
    } else if value == Term::atom(arinsal_term::atoms::FALSE) {
        set_session_silent(c_p, session, false);
    }
}

/// The function and line of the return address on top of `c_p`'s stack (`c_p->stop[0]`), as
/// `{caller}` and `{caller_line}` report it; `None` is `undefined`.
pub(crate) struct MatchCaller {
    pub(crate) module: Term,
    pub(crate) function: Term,
    pub(crate) arity: Term,
    /// The file and line of the call, `None` when the location is invalid.
    pub(crate) location: Option<(Term, Term)>,
}

/// `matchCaller` and `matchCallerLine` of `db_prog_match`: look up the return address at
/// `c_p->stop[0]`.
// Port of erts/emulator/beam/erl_db_util.c:2879-2943 (matchCaller, matchCallerLine), OTP-29.1.1.
pub(crate) fn match_caller(c_p: &Process) -> Option<MatchCaller> {
    // `is_not_CP(t)`: a word that is no code address names no function.
    let cp_offset = arinsal_term::erts_cp_size() - 1;
    let word = c_p.stack_get(cp_offset)?.tagged_word() as usize;
    let mut native = std::mem::MaybeUninit::uninit();
    let native =
        crate::beam_ranges::erts_lookup_function_info(&mut native, word.saturating_sub(1), true);
    if !native.present() {
        return None;
    }
    let mfa = native.mfa();
    let location = (native.loc() != crate::beam_ranges::LINE_INVALID_LOCATION).then(|| {
        (
            native.file(),
            Term::make_small(i64::from(crate::beam_ranges::loc_line(native.loc()))),
        )
    });
    Some(MatchCaller {
        module: mfa.module,
        function: mfa.function,
        arity: Term::make_small(mfa.arity as i64),
        location,
    })
}

// Port of erts/emulator/beam/erl_db_util.c:3007-3018 (matchSilent), OTP-29.1.1.
fn set_session_silent(process: &Process, session: u64, silent: bool) {
    process.change_own_tracee::<_>(F_SENSITIVE, |refs| {
        if let Some(reference) = refs.find_mut(|reference| reference.session.key() == session) {
            let flags = reference.flags();
            reference.set_flags(if silent {
                flags | SILENT
            } else {
                flags & !SILENT
            });
        }
    });
}
