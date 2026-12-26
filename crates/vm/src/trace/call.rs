//! The call event of a traced function and the breakpoint of one session: asking the tracer,
//! running the match specification, reporting `{M, F, Args}`, counting, call time and memory
//! accounting, and pushing the return frames.
//!
//! Port of erts/emulator/beam/erl_trace.c (erts_call_trace) and beam_bp.c (do_call_trace,
//! do_session_breakpoint), OTP-29.1.1.

use super::flags::{ARITY, CALL, F_SENSITIVE, RETURN_TO, SILENT, TIMESTAMP};
use super::frame::{
    BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ, ReturnTrace, TraceFrameKind, fixup_cp_before_trace,
    push_call_trace_frames, push_frame_words, restore_cp_after_trace, trace_frame_words_at,
    weak_id_term,
};
use super::raw::{self, ErtsTracer};
use super::tracee_refs::{
    find_session_ref, get_tracer_ref_flags, is_tracer_ref_enabled, may_remove_tracer_ref,
};
use super::tracer_nif::{ErtsTracerOpt, call_enabled_tracer, send_to_tracer_nif_raw};
use crate::Process;
use arinsal_term::{Atom, Term, atoms};

/// `MATCH_SET_RETURN_TO_TRACE`: set by `erts_call_trace`, not by the match program.
// Port of erts/emulator/beam/global.h (MATCH_SET_RETURN_TO_TRACE), OTP-29.1.1.
const MATCH_SET_RETURN_TO_TRACE: u32 = 0x2;
const MATCH_SET_RX_TRACE: u32 = crate::db::match_spec::MATCH_SET_RETURN_TRACE
    | crate::db::match_spec::MATCH_SET_EXCEPTION_TRACE;

/// Whose tracer a call event goes to (`ref` / `*tracer_p` of `erts_call_trace`).
#[derive(Clone, Copy)]
enum CallTracer {
    /// The process tracer and flags of the session's reference.
    Ref { session: raw::SessionPointer },
    /// A meta trace: this tracer and fixed flags.
    Meta { tracer: Term },
}

/// The call event of a traced function: ask the tracer, run the match specification and
/// report `{M, F, Args}`. Returns the `MATCH_SET_*` frames the call wants. A meta tracer that
/// is to be removed is set to nil in `tracer`.
// Port of erts/emulator/beam/erl_trace.c (erts_call_trace), OTP-29.1.1.
fn erts_call_trace(
    p: &mut crate::CP<'_>,
    (module, function): (Atom, Atom),
    match_spec: Option<&crate::db::match_spec::MatchProgram>,
    args: &[Term],
    local: bool,
    tracer: &mut CallTracer,
) -> u32 {
    let id = Term::from(p.pid());
    let mut tnif = None;
    let (mut word, mut tracee_flags) = match *tracer {
        CallTracer::Ref { session } => {
            // `trace_status` and then `call` are asked before the match specification runs.
            let mut ask = |topt, tag| is_own_ref_enabled(p, session, &mut tnif, topt, tag);
            if ask(ErtsTracerOpt::Enabled, atoms::TRACE_STATUS).is_none() {
                return 0;
            }
            let Some(found) = ask(ErtsTracerOpt::ECall, atoms::CALL) else {
                return 0;
            };
            found
        }
        CallTracer::Meta { tracer: meta } => {
            // No trace messages for sensitive processes (`generic_breakpoint` returned).
            if meta == Term::NIL {
                return 0;
            }
            let status = call_enabled_tracer(
                meta,
                Some(&mut tnif),
                ErtsTracerOpt::Enabled,
                Term::atom(atoms::TRACE_STATUS),
                id,
            );
            if status == Term::atom(atoms::DISCARD) {
                return 0;
            }
            if status != Term::atom(atoms::TRACE) {
                *tracer = CallTracer::Meta { tracer: Term::NIL };
                return 0;
            }
            if call_enabled_tracer(
                meta,
                Some(&mut tnif),
                ErtsTracerOpt::TCall,
                Term::atom(atoms::CALL),
                id,
            ) != Term::atom(atoms::TRACE)
            {
                return 0;
            }
            (meta, CALL | TIMESTAMP)
        }
    };

    let mut return_flags = 0;
    let mut pam_result = Term::atom(atoms::TRUE);
    // The match specification may remove the tracer, whose event is still to be sent.
    let pre_ms_tracer;
    if let Some(spec) = match_spec {
        pre_ms_tracer = ErtsTracer::new(word);
        word = pre_ms_tracer.word();
        // The call's arguments are the program's argument array. No matching clause is
        // `false`.
        // Port of erts/emulator/beam/erl_trace.c:1266 (erts_call_trace), OTP-29.1.1.
        pam_result = spec.run_trace(
            p,
            args,
            crate::db::match_spec::ERTS_PAM_TMP_RESULT,
            &mut return_flags,
        );
    }

    match *tracer {
        CallTracer::Meta { .. } => {
            if pam_result == Term::atom(atoms::FALSE) {
                return return_flags;
            }
        }
        CallTracer::Ref { session } => {
            if match_spec.is_some() {
                // The match specification may have removed the session's reference.
                tracee_flags = get_tracer_ref_flags(p.process(), session).unwrap_or(0);
            }
            if tracee_flags & SILENT != 0 {
                crate::db::match_spec::erts_match_set_release_result_trace(p.process(), pam_result);
                return 0;
            }
            if pam_result == Term::atom(atoms::FALSE) {
                return return_flags;
            }
            if local && tracee_flags & RETURN_TO != 0 {
                return_flags |= MATCH_SET_RETURN_TO_TRACE;
            }
        }
    }

    let mfa = call_mfa_term(p, module, function, args, tracee_flags & ARITY != 0);
    send_to_tracer_nif_raw(
        Some(p.as_non_null()),
        None,
        word,
        tracee_flags,
        id,
        tnif,
        ErtsTracerOpt::TCall,
        Term::atom(atoms::CALL),
        mfa,
        None,
        pam_result,
    );
    if match_spec.is_some() {
        crate::db::match_spec::erts_match_set_release_result_trace(p.process(), pam_result);
    }
    return_flags
}

/// `is_tracer_ref_enabled(p, ERTS_PROC_LOCK_MAIN, &p->common, ref, ...)` of the running
/// process's reference in `session`: its tracer word and flags when it wants the event.
// Port of erts/emulator/beam/erl_trace.c (erts_call_trace, is_tracer_ref_enabled), OTP-29.1.1.
fn is_own_ref_enabled(
    p: &mut crate::CP<'_>,
    session: raw::SessionPointer,
    tnif: &mut Option<raw::TracerNifRef>,
    topt: ErtsTracerOpt,
    tag: Atom,
) -> Option<(Term, u64)> {
    let id = p.pid().into();
    let (found, enabled) = raw::with_tracee_refs(p.process(), |refs| {
        let reference = find_session_ref(refs, session)?;
        let word = reference.tracer.word();
        let enabled = is_tracer_ref_enabled(
            (reference.session.is_alive(), word),
            id,
            Some(tnif),
            topt,
            tag,
        );
        Some(((word, reference.flags()), enabled))
    })?;
    match enabled {
        Some(enabled) => enabled.then_some(found),
        None => {
            // The tracee is the current process: the reference goes right away.
            if may_remove_tracer_ref() {
                p.process().change_own_tracee::<_>(F_SENSITIVE, |refs| {
                    refs.retain(|reference| reference.session != session);
                });
            }
            None
        }
    }
}

/// One call trace of a breakpoint and the return frames it asks for, pushed below the caller's
/// return address.
// Port of erts/emulator/beam/beam_bp.c (do_call_trace), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The arguments of do_call_trace.
fn do_call_trace(
    p: &mut crate::CP<'_>,
    mfa: (Atom, Atom),
    info: usize,
    reg: &mut [Term],
    local: bool,
    match_spec: Option<&crate::db::match_spec::MatchProgram>,
    session: u64,
    mut tracer: CallTracer,
) -> CallTracer {
    let (cp_save, return_to_trace) = fixup_cp_before_trace(p, session);
    let flags = erts_call_trace(p, mfa, match_spec, reg, local, &mut tracer);
    restore_cp_after_trace(p, cp_save);
    let return_to = flags & MATCH_SET_RETURN_TO_TRACE != 0 && !return_to_trace;
    let return_trace = (flags & MATCH_SET_RX_TRACE != 0).then(|| ReturnTrace {
        info,
        exception_trace: flags & crate::db::match_spec::MATCH_SET_EXCEPTION_TRACE != 0,
        // The frame holds `erts_tracer_true`, or a copy of the meta tracer.
        tracer: match tracer {
            CallTracer::Ref { .. } => Term::atom(atoms::TRUE),
            CallTracer::Meta { tracer } => tracer,
        },
    });
    push_call_trace_frames(p, session, return_to, return_trace, reg);
    tracer
}

/// One session's breakpoint of a call: sends the call events, counts, accounts call time and
/// memory and pushes the return frames, each one right away below the caller's return address
/// as erts does. Returns the breakpoint flags of the session, with the trace bits cleared
/// when the session does not trace calls of this process.
// Port of erts/emulator/beam/beam_bp.c (do_session_breakpoint and do_call_trace), OTP-29.1.1.
pub(crate) fn do_session_breakpoint(
    p: &mut crate::CP<'_>,
    ci: usize,
    mfa: &arinsal_term::ErtsCodeMfa,
    reg: &mut [Term],
    g: &crate::trace_bp::GenericBp,
) -> u32 {
    use crate::proc_create::raw::{ERTS_PSD_CALL_MEMORY_BP, ERTS_PSD_CALL_TIME_BP};
    use crate::trace_bp::{
        BPF_COUNT_ACTIVE, BPF_GLOBAL_TRACE, BPF_LOCAL_TRACE, BPF_MEM_TRACE, BPF_MEM_TRACE_ACTIVE,
        BPF_META_TRACE, BPF_TIME_TRACE, BPF_TIME_TRACE_ACTIVE,
    };
    if !g.session.is_alive() {
        return 0;
    }
    let ref_flags = get_tracer_ref_flags(p.process(), g.session);
    let bp = g.data(crate::trace_bp::erts_active_bp_ix());
    let mut bp_flags = bp.flags;
    let acc_flags = BPF_TIME_TRACE_ACTIVE | BPF_MEM_TRACE_ACTIVE;
    if bp_flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE | acc_flags) != 0
        && ref_flags.is_none_or(|flags| flags & CALL == 0)
    {
        // The session does not trace calls of this process.
        bp_flags &= !(BPF_LOCAL_TRACE
            | BPF_GLOBAL_TRACE
            | BPF_TIME_TRACE
            | BPF_TIME_TRACE_ACTIVE
            | BPF_MEM_TRACE
            | BPF_MEM_TRACE_ACTIVE);
    } else if bp_flags & (BPF_LOCAL_TRACE | BPF_GLOBAL_TRACE) != 0 {
        do_call_trace(
            p,
            mfa_atoms(mfa),
            ci,
            reg,
            bp_flags & BPF_LOCAL_TRACE != 0,
            bp.local_ms.as_ref(),
            g.session.key(),
            CallTracer::Ref { session: g.session },
        );
    }
    if bp_flags & BPF_META_TRACE != 0 {
        let meta = bp.meta_tracer();
        // Meta trace: fixed flags, independent of the process flags.
        let old_tracer = meta.tracer();
        let new_tracer = do_call_trace(
            p,
            mfa_atoms(mfa),
            ci,
            reg,
            true,
            bp.meta_ms.as_ref(),
            g.session.key(),
            CallTracer::Meta { tracer: old_tracer },
        );
        if matches!(new_tracer, CallTracer::Meta { tracer } if tracer != old_tracer) {
            meta.clear(old_tracer);
        }
    }
    if bp_flags & BPF_COUNT_ACTIVE != 0 {
        bp.count()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    if bp_flags & acc_flags != 0 {
        let mut prev_info = None;
        if bp_flags & BPF_TIME_TRACE_ACTIVE != 0 {
            let time = crate::trace_bp::get_mtime();
            prev_info = crate::trace_bp::erts_trace_call_acc(
                p,
                g.session,
                ci,
                |_| time,
                ERTS_PSD_CALL_TIME_BP,
                bp.time(),
            );
        }
        if bp_flags & BPF_MEM_TRACE_ACTIVE != 0 {
            let words = p.process().allocated_words(0);
            let initial_call = is_initial_call(p.process(), mfa);
            prev_info = crate::trace_bp::erts_trace_call_acc(
                p,
                g.session,
                ci,
                // The initial call of a process starts counting from zero.
                |allocated| match allocated {
                    None if initial_call => 0,
                    allocated => words + allocated.unwrap_or(0),
                },
                ERTS_PSD_CALL_MEMORY_BP,
                bp.memory(),
            );
        }
        // No call acc frame on top of another trace frame, so tail recursion does not grow
        // the stack.
        if trace_frame_words_at(p.process(), 0).is_none() {
            let need = arinsal_term::erts_cp_size() + BEAM_RETURN_CALL_ACC_TRACE_FRAME_SZ;
            if p.heap().heap_words_left() < need {
                p.erts_garbage_collect(need, reg);
            }
            push_frame_words(
                p,
                TraceFrameKind::CallTraceReturn,
                &[
                    // `make_cp(erts_codeinfo_to_code(prev_info))`.
                    prev_info.map_or(Term::NIL, |prev| {
                        arinsal_term::make_cp(arinsal_term::ErtsCodePtr::from_addr(
                            prev + core::mem::size_of::<arinsal_term::ErtsCodeInfo>(),
                        ))
                    }),
                    Term::make_small(i64::from(bp_flags)),
                    weak_id_term(g.session.weak_id()),
                ],
            );
        }
    }
    bp_flags
}

/// The module and function atoms of a code info's MFA.
fn mfa_atoms(mfa: &arinsal_term::ErtsCodeMfa) -> (arinsal_term::Atom, arinsal_term::Atom) {
    let atom = |term: Term| term.as_atom().expect("the MFA of a code info holds atoms");
    (atom(mfa.module), atom(mfa.function))
}

/// Whether `mfa` is the initial call of the process (`c_p->u.initial`).
// Port of erts/emulator/beam/beam_bp.c (do_session_breakpoint, the call_memory branch),
// OTP-29.1.1.
fn is_initial_call(process: &Process, mfa: &arinsal_term::ErtsCodeMfa) -> bool {
    let initial = process.initial_mfa();
    initial.function == mfa.function && initial.module == mfa.module && initial.arity == mfa.arity
}

/// The `{M, F, Args}` (or `{M, F, Arity}`) tuple of a call event.
// Port of erts/emulator/beam/erl_trace.c:1330-1350 (erts_call_trace, mfa_tuple), OTP-29.1.1.
fn call_mfa_term(
    p: &mut crate::CP<'_>,
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    args: &[Term],
    arity_only: bool,
) -> Term {
    // One reservation: the whole term goes to a heap fragment when the heap has no room for it.
    let mut hp = p
        .heap_mut()
        .halloc(4 + if arity_only { 0 } else { args.len() * 2 });
    let third = if arity_only {
        Term::make_small(args.len() as i64)
    } else {
        args.iter()
            .rev()
            .fold(Term::NIL, |tail, &arg| hp.take(2).cons_at(arg, tail))
    };
    hp.tuple3_at(Term::atom(module), Term::atom(function), third)
}
