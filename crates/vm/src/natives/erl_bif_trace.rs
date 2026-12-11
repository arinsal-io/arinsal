//! The trace, seq_trace, system_profile and system_monitor BIFs of erl_bif_trace.c.
//!
//! Port of erts/emulator/beam/erl_bif_trace.c, OTP-29.1.1. Each BIF is `bif_table[].f` with
//! `(c_p, reg, I)`. Helpers erts keeps in erl_trace.c stay in `natives::misc` /
//! `natives::erts_debug` / `erl_trace.rs`.
// Port of erts/emulator/beam/erl_bif_trace.c

use crate::Process;
use crate::bif_table::{self, bif_args};
use crate::code_ix::{
    erts_active_code_ix, erts_schedule_code_barrier, release_code_mod_permission,
    try_seize_code_mod_permission,
};
use crate::db::match_spec::MatchProgram;
use crate::erl_trace::ERTS_CPU_TIMESTAMP;
use crate::natives::bif::{
    badarg_ext, bif_badarg, bif_badarg_with_cause, erts_bif_prep_error, erts_bif_prep_trap,
};
use crate::trace::raw::SessionRef;
use crate::trace::{ErtsTraceSession, ErtsTracer, erts_term_to_tracer, erts_tracer_to_term};
use crate::trace_bp::{self, BpFunction, BreakOp, TimemSnapshot};
use crate::{Pid, ProcRef};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::Cons;
use arinsal_term::{
    Atom, ErtsCodeMfa, ErtsCodePtr, HeapAlloc, MagicBin, Term, TermBuilder, TermKind, atoms,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[path = "erl_bif_trace/raw.rs"]
mod raw;
use raw::{FINISH_BP, TRACE_INFO_STATE};

mod system_monitor;

static TRACE_INFO_FINISH_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
/// `ErtsTraceSession erts_trace_session_0`, also the head of the session list.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_session_0), OTP-29.1.1.
static ERTS_TRACE_SESSION_0: crate::trace::ErtsTraceSession =
    crate::trace::ErtsTraceSession::legacy();
pub(crate) static ERTS_NEW_PROCS_TRACE_CNT: AtomicU64 = AtomicU64::new(0);
pub(crate) static ERTS_NEW_PORTS_TRACE_CNT: AtomicU64 = AtomicU64::new(0);
pub(crate) static ERTS_TRACE_CLEANER_LISTS: crate::trace::raw::TraceCleanerLists =
    crate::trace::raw::TraceCleanerLists::new();

/// Set up the session list lock and the private trace-info epilogue. The static initializer of
/// `erts_trace_session_0` is its `erts_trace_session_init`.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_bif_trace_init), OTP-29.1.1.
pub(crate) fn erts_bif_trace_init() {
    erts_trace_session_list_lock().init();
    crate::natives::bif::erts_init_trap_export(
        &TRACE_INFO_FINISH_EXPORT,
        "erlang",
        "trace_info_finish",
        1,
        crate::bif_table::bif!(bif_trace_info_finish_trap),
    );
}

/// The legacy session is also the head of the global session list.
#[inline]
pub(crate) fn erts_trace_session_0() -> &'static crate::trace::ErtsTraceSession {
    &ERTS_TRACE_SESSION_0
}

/// The lock protecting the intrusive links of the trace-session list.
#[inline]
pub(crate) fn erts_trace_session_list_lock() -> &'static crate::trace::raw::TraceSessionList {
    &crate::trace::raw::ERTS_TRACE_SESSION_LIST_LOCK
}

/// Whether any session has an `on_load` pattern. The caller holds code modification
/// permission.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_is_on_load_trace_enabled), OTP-29.1.1.
pub(crate) fn erts_is_on_load_trace_enabled() -> bool {
    let mut enabled = false;
    crate::trace::walk_sessions(|session| {
        enabled = session.on_load.with(|on_load| on_load.is_on);
        !enabled
    });
    enabled
}

/// The cleaner process retained when `erl_start` creates system processes.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_cleaner) and erl_init.c (erl_start).
pub(crate) static ERTS_TRACE_CLEANER: crate::erl_process::ProcStatic =
    crate::erl_process::ProcStatic::new();

/// `erts_trace_cleaner:check/0`.
// Port of erts/emulator/beam/erl_bif_trace.c:605 (erts_trace_cleaner_check_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_trace_cleaner_check_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(
        Term::atom(if crate::trace::trace_cleaner_check() {
            atoms::TRUE
        } else {
            atoms::FALSE
        })
        .word(),
    )
}

/// `erts_trace_cleaner:send_trace_clean_signal/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:650
// (erts_trace_cleaner_send_trace_clean_signal_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_trace_cleaner_send_trace_clean_signal_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [to] = bif_args::<1>(reg);
    let pid = crate::CP::bif_p(c_p.cast()).proc_ptr().pid();
    if ERTS_TRACE_CLEANER
        .get()
        .expect("trace cleaner is running")
        .pid()
        != pid
    {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_error(
            c_p,
            arinsal_term::exc::EXC_NOTSUP,
        ));
    }
    if let Some(pid) = Pid::from_term(to) {
        let sent = crate::process::erts_proc_sig_send_rpc_request(
            c_p.cast(),
            pid,
            false,
            crate::trace::handle_trace_clean_rpc,
            None,
        )
        .is_some();
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(if sent {
            atoms::TRUE
        } else {
            atoms::FALSE
        })));
    }
    if to.is_port() {
        // erl_bif_trace.c:665: erts_id2port_sflgs(.., ERTS_PORT_SFLGS_INVALID_LOOKUP).
        crate::port::erts_port().id2port_sflgs(to, crate::drv::SFLGS_INVALID_LOOKUP, |port| {
            crate::trace::delete_unalive_port_refs(&port)
        });
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::FALSE)));
    }
    crate::native_hooks::from_raw(crate::natives::bif::bif_error(
        c_p,
        arinsal_term::exc::EXC_BADARG,
    ))
}

/// `BIF_ERROR(BIF_P, BADARG)` of a BIF helper: `THE_NON_VALUE` with `freason = BADARG`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn badarg(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

fn make_list(p: &mut crate::CP<'_>, values: impl IntoIterator<Item = Term>) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).list_from_iter(values)
}

fn make_tuple(p: &mut crate::CP<'_>, values: &[Term]) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).tuple(values)
}

/// `erts_internal:trace_session_create/3`.
// Port of erts/emulator/beam/erl_bif_trace.c:1232 (erts_internal_trace_session_create_3),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_session_create_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [name, tracer, options] = bif_args::<3>(reg);
    crate::native_hooks::from_raw(trace_session_create(p, name, tracer, options).word())
}

/// `erts_internal:trace_session_destroy/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:1278 (erts_internal_trace_session_destroy_1),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_session_destroy_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = bif_args::<1>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_SESSION_DESTROY_1),
            &args,
        ));
    }
    let Some(session) = crate::trace::term_to_session(args[0], true) else {
        release_code_mod_permission();
        return crate::native_hooks::from_raw(bif_badarg_with_cause(
            c_p,
            Term::atom(atoms::BADOPT),
        ));
    };
    if !crate::trace::begin_destroy_session(session.get()) {
        release_code_mod_permission();
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::FALSE)));
    }
    let finish = prepare_clear_all_trace_pattern(session);
    start_smp_bp_finisher(p.proc_ptr(), finish);
    crate::native_hooks::from_raw(erts_bif_yield_return(p, Term::atom(atoms::TRUE)))
}

/// `erlang:trace_info/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:1386 (trace_info_2), OTP-29.1.1.
pub(crate) extern "C" fn trace_info_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args @ [spec, item] = bif_args::<2>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERLANG_TRACE_INFO_2),
            &args,
        ));
    }
    let session = default_session();
    let mut continued = false;
    let result = trace_info(p, Some(&session), spec, item, &mut continued);
    if !continued {
        release_code_mod_permission();
    }
    crate::native_hooks::from_raw(result.word())
}

/// `erts_internal:trace_info/3`.
// Port of erts/emulator/beam/erl_bif_trace.c:1407 (erts_internal_trace_info_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_info_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args @ [session, spec, item] = bif_args::<3>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_INFO_3),
            &args,
        ));
    }
    let session = if session == Term::atom(atoms::ANY) {
        None
    } else {
        let Some(session) = live_session(session) else {
            release_code_mod_permission();
            return crate::native_hooks::from_raw(bif_badarg_with_cause(
                c_p,
                Term::atom(atoms::SESSION),
            ));
        };
        Some(session)
    };
    let mut continued = false;
    let result = trace_info(p, session.as_ref(), spec, item, &mut continued);
    if !continued {
        release_code_mod_permission();
    }
    crate::native_hooks::from_raw(result.word())
}

/// `erts_internal:trace/3` seizes code-modification permission or traps to this export.
// Port of erts/emulator/beam/erl_bif_trace.c:889-896 (erts_internal_trace_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args @ [spec, how, flags] = bif_args::<3>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_3),
            &args,
        ));
    }
    let session = default_session();
    let result = trace(p, &session, spec, how, flags);
    release_code_mod_permission();
    crate::native_hooks::from_raw(result.word())
}

/// `erts_internal:trace/4` resolves its session after acquiring code-modification permission.
// Port of erts/emulator/beam/erl_bif_trace.c:899-918 (erts_internal_trace_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args @ [session, spec, how, flags] = bif_args::<4>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_4),
            &args,
        ));
    }
    let Some(session) = live_session(session) else {
        release_code_mod_permission();
        return crate::native_hooks::from_raw(bif_badarg_with_cause(
            c_p,
            Term::atom(atoms::SESSION),
        ));
    };
    let result = trace(p, &session, spec, how, flags);
    release_code_mod_permission();
    crate::native_hooks::from_raw(result.word())
}

/// `erts_internal:trace_pattern/3` seizes code-modification permission or traps to this export.
// Port of erts/emulator/beam/erl_bif_trace.c:303-311 (erts_internal_trace_pattern_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_pattern_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args @ [spec, pattern, flags] = bif_args::<3>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_PATTERN_3),
            &args,
        ));
    }
    let session = default_session();
    crate::native_hooks::from_raw(trace_pattern(p, session, spec, pattern, flags).word())
}

/// `erts_internal:trace_pattern/4` releases permission on an invalid session.
// Port of erts/emulator/beam/erl_bif_trace.c:315-331 (erts_internal_trace_pattern_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_pattern_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args @ [session, spec, pattern, flags] = bif_args::<4>(reg);
    if !try_seize_code_mod_permission(p.proc_ptr()) {
        return crate::native_hooks::from_raw(erts_bif_prep_yield(
            p,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_PATTERN_4),
            &args,
        ));
    }
    let Some(session) = live_session(session) else {
        release_code_mod_permission();
        return crate::native_hooks::from_raw(bif_badarg_with_cause(
            c_p,
            Term::atom(atoms::SESSION),
        ));
    };
    let result = trace_pattern(p, session, spec, pattern, flags);
    crate::native_hooks::from_raw(result.word())
}

// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_YIELD1..4), OTP-29.1.1.
fn erts_bif_prep_yield(
    p: &mut crate::CP<'_>,
    export: &'static arinsal_term::ExportEntry,
    args: &[Term],
) -> u64 {
    crate::bif_traps::vbump_all_reds(p);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    erts_bif_prep_trap(p, reg, export, args);
    arinsal_term::THE_NON_VALUE
}

// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD_RETURN), OTP-29.1.1.
fn erts_bif_yield_return(p: &mut crate::CP<'_>, value: Term) -> u64 {
    erts_bif_prep_yield(
        p,
        crate::natives::bif::bif_return_trap_export(),
        &[value, Term::atom(atoms::UNDEFINED)],
    )
}

/// `finish_bp` holds the write permission and the staged session through every barrier.
// Port of erts/emulator/beam/erl_bif_trace.c (finish_bp), OTP-29.1.1.
pub(crate) struct FinishBp {
    current: u8,
    install: bool,
    local: bool,
    global: bool,
    functions: Vec<BpFunction>,
    exports: Vec<BpFunction>,
    session: SessionRef,
    stager: Option<ProcRef>,
}

impl FinishBp {
    fn new(session: SessionRef, install: bool, local: bool, global: bool) -> Self {
        Self {
            current: 0,
            install,
            local,
            global,
            functions: Vec::new(),
            exports: Vec::new(),
            session,
            stager: None,
        }
    }

    /// Run one barrier phase and tell the finisher whether more work remains.
    // Port of erts/emulator/beam/erl_bif_trace.c:2842 (erts_finish_breakpointing), OTP-29.1.1.
    pub(crate) fn finish_breakpointing(&mut self) -> bool {
        let current = self.current;
        self.current += 1;
        if current == 0 && self.install {
            if self.local {
                trace_bp::erts_install_breakpoints(&self.functions);
                return true;
            }
            if self.global {
                trace_bp::install_exp_breakpoints(&self.exports);
                return true;
            }
        }
        match current {
            0 | 1 => {
                self.current = 2;
                trace_bp::erts_commit_staged_bp();
            }
            2 if self.local || self.global => {
                if (self.local && !self.install) || (self.global && self.install) {
                    trace_bp::erts_uninstall_breakpoints(&self.functions);
                }
                if (self.global && !self.install) || (self.local && self.install) {
                    trace_bp::uninstall_exp_breakpoints(&self.exports);
                }
            }
            2 | 3 => {
                self.current = 4;
                trace_bp::erts_consolidate_all_bp_data(&self.functions, &self.exports);
                self.exports = Vec::new();
                self.functions = Vec::new();
                crate::trace::consolidate_event_tracing(&self.session);
            }
            4 => {
                trace_bp::erts_free_breakpoints();
                return false;
            }
            _ => unreachable!("invalid finish_bp stage"),
        }
        true
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:507-516 (trace_pattern), OTP-29.1.1.
fn start_smp_bp_finisher(stager: crate::ProcPtr, mut finish: FinishBp) {
    finish.stager = Some(stager.erts_proc_inc_refc());
    schedule_smp_bp_finisher(finish);
    stager.erts_suspend_self();
}

/// Schedule the first breakpoint barrier for a BIF or the session destructor.
// Port of erts/emulator/beam/erl_bif_trace.c:507-516,1324-1348, OTP-29.1.1.
pub(crate) fn schedule_smp_bp_finisher(finish: FinishBp) {
    FINISH_BP.with_pending(|pending| {
        assert!(pending.is_none());
        *pending = Some(finish);
    });
    erts_schedule_code_barrier(&FINISH_BP.barrier, smp_bp_finisher, std::ptr::null_mut());
}

// Port of erts/emulator/beam/erl_bif_trace.c:535 (smp_bp_finisher), OTP-29.1.1.
fn smp_bp_finisher(data: *mut ()) {
    let finished = FINISH_BP.with_pending(|pending| {
        let finish = pending
            .as_mut()
            .expect("breakpoint state across the code barrier");
        if finish.finish_breakpointing() {
            return None;
        }
        pending.take()
    });
    let Some(finish) = finished else {
        erts_schedule_code_barrier(&FINISH_BP.barrier, smp_bp_finisher, data);
        return;
    };
    if !finish.session.is_alive() {
        crate::trace::finish_destroy_session(&finish.session);
    }
    release_code_mod_permission();
    if let Some(stager) = finish.stager {
        resume_trace_process(stager);
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:574-580,2089-2094, OTP-29.1.1.
fn resume_trace_process(process: ProcRef) {
    let mut status = process.lock_status();
    if process.proc_state().load(Ordering::Relaxed) & crate::psflg::EXITING == 0 {
        process.erts_resume_locked(&mut status);
    }
}

/// Schedule the zero-reference session destructor on a normal scheduler.
// Port of erts/emulator/beam/erl_bif_trace.c:1189 (tracer_session_destructor), OTP-29.1.1.
pub(crate) fn schedule_trace_session_destroy_aux(session: &crate::trace::ErtsTraceSession) {
    let scheduler_id = match crate::erts_get_scheduler_id() {
        0 => 1,
        id => id,
    };
    crate::code_ix::raw::schedule_code_mod_aux(
        scheduler_id,
        trace_session_destroy_aux,
        std::ptr::from_ref(session).expose_provenance(),
    );
}

// Port of erts/emulator/beam/erl_bif_trace.c:1324 (trace_session_destroy_aux), OTP-29.1.1.
fn trace_session_destroy_aux(arg: *mut std::ffi::c_void) {
    let address = arg.addr();
    let session = crate::trace::raw::PendingSessionRef::from_address(address)
        .expect("the destructor retains its session through aux work");
    if !crate::code_ix::try_seize_code_mod_permission_aux(trace_session_destroy_aux, address) {
        return;
    }
    assert!(crate::trace::begin_destroy_session(&session));
    let finish = prepare_clear_all_trace_pattern(session.claim());
    schedule_smp_bp_finisher(finish);
}

/// Stage the local, export and event state of a session being destroyed.
// Port of erts/emulator/beam/erl_bif_trace.c:2740 (prepare_clear_all_trace_pattern), OTP-29.1.1.
pub(crate) fn prepare_clear_all_trace_pattern(session: SessionRef) -> FinishBp {
    let mut finish = FinishBp::new(session, false, true, true);
    let mfa = ErtsCodeMfa {
        module: 0,
        function: 0,
        arity: 0,
    };
    finish.exports = trace_bp::erts_bp_match_export(&mfa, 0);
    finish.functions = trace_bp::erts_bp_match_functions(&mfa, 0, false);
    trace_bp::stage_clear_session(finish.session.get(), &finish.exports, &finish.functions);
    crate::trace::stage_clear_event_patterns(&finish.session);
    finish
}

/// `trace_info_state` lasts through the three sampling barriers and the private trap.
// Port of erts/emulator/beam/erl_bif_trace.c:1906 (trace_info_state), OTP-29.1.1.
pub(crate) struct TraceInfoState {
    phase: u8,
    p: Option<ProcRef>,
    session: SessionRef,
    mfa: ErtsCodeMfa,
    code_info: usize,
    key: Term,
    want: u32,
    trap_mbin: Option<MagicBin>,
    time: Option<TimemSnapshot>,
    memory: Option<TimemSnapshot>,
}

struct TraceInfoTrap {
    is_active: AtomicBool,
}

arinsal_term::magic_payload!(TraceInfoTrap => trace_info_trap_destructor);

// Port of erts/emulator/beam/erl_bif_trace.c:2028 (trace_info_trap_destructor), OTP-29.1.1.
impl Drop for TraceInfoTrap {
    fn drop(&mut self) {
        if *self.is_active.get_mut() {
            let state = TRACE_INFO_STATE
                .with_pending(Option::take)
                .expect("an active trace-info trap owns the sampling state");
            debug_assert!(state.trap_mbin.is_none());
            drop((state.time, state.memory));
            release_code_mod_permission();
        }
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:1967-1986,2009-2026 (trace_info_trap_arg),
// OTP-29.1.1.
fn trace_info_trap(
    p: &mut crate::CP<'_>,
    session: SessionRef,
    mfa: ErtsCodeMfa,
    code_info: usize,
    key: Term,
    want: u32,
) {
    // Port of erts/emulator/beam/erl_binary.h:416 (erts_create_magic_binary_x ->
    // erts_make_magic_ref_in_array), OTP-29.1.1.
    let mut refn = [0; 3];
    crate::unique::erts_make_magic_ref_in_array(&mut refn);
    let bin = MagicBin::with_erts_payload_size_and_refn(
        TraceInfoTrap {
            is_active: AtomicBool::new(true),
        },
        std::mem::size_of::<TraceInfoTrap>(),
        refn,
    );
    let arg =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).magic_ref(bin.clone());
    let stager = p.proc_ptr();
    let stager_ref = stager.erts_proc_inc_refc();
    stager.erts_suspend_self();
    erts_bif_prep_yield(p, TRACE_INFO_FINISH_EXPORT.get(), &[arg]);
    TRACE_INFO_STATE.with_pending(|pending| {
        assert!(pending.is_none());
        *pending = Some(TraceInfoState {
            phase: 0,
            p: Some(stager_ref),
            session,
            mfa,
            code_info,
            key,
            want,
            trap_mbin: Some(bin),
            time: None,
            memory: None,
        });
    });
    erts_schedule_code_barrier(
        &TRACE_INFO_STATE.barrier,
        trace_info_finisher,
        std::ptr::null_mut(),
    );
}

// Port of erts/emulator/beam/erl_bif_trace.c:2052 (trace_info_finisher), OTP-29.1.1.
fn trace_info_finisher(_data: *mut ()) {
    let finished = TRACE_INFO_STATE.with_pending(|pending| {
        let state = pending
            .as_mut()
            .expect("trace-info state across the code barrier");
        let phase = state.phase;
        state.phase += 1;
        match phase {
            0 => trace_bp::erts_commit_staged_bp(),
            1 => {
                (state.time, state.memory) =
                    trace_bp::collect_timem_info(state.session.get(), state.code_info, state.want);
                trace_bp::erts_commit_staged_bp();
            }
            2 => {
                trace_bp::consolidate_timem_info(state.session.get(), state.code_info, state.want);
                let bin = state
                    .trap_mbin
                    .take()
                    .expect("finisher owns a trap binary reference");
                let p = state
                    .p
                    .take()
                    .expect("trace-info caller is retained until resume");
                return Some((p, bin));
            }
            _ => unreachable!("invalid trace_info_finisher phase"),
        }
        None
    });
    if let Some((p, bin)) = finished {
        // The last binary reference can run the destructor and release permission.
        drop(bin);
        resume_trace_process(p);
        return;
    }
    erts_schedule_code_barrier(
        &TRACE_INFO_STATE.barrier,
        trace_info_finisher,
        std::ptr::null_mut(),
    );
}

// Port of erts/emulator/beam/erl_bif_trace.c:2103 (bif_trace_info_finish_trap), OTP-29.1.1.
extern "C" fn bif_trace_info_finish_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = bif_args::<1>(reg);
    let state = TRACE_INFO_STATE
        .with_pending(Option::take)
        .expect("trace info finished");
    debug_assert_eq!(state.phase, 3);
    let mut info = trace_bp::function_info(
        state.session.get(),
        Some(state.code_info),
        export_info(&state.mfa),
        state.want,
    );
    if state.time.is_some() {
        info.time = state.time;
    }
    if state.memory.is_some() {
        info.memory = state.memory;
    }
    let result = trace_info_func_epilogue(p, state.key, info);
    arg.with_magic_payload::<TraceInfoTrap, _>(|trap| {
        trap.is_active.store(false, Ordering::Relaxed);
    })
    .expect("the private trap has its magic reference");
    release_code_mod_permission();
    crate::native_hooks::from_raw(result.word())
}

/// `erlang:seq_trace/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:3025 (seq_trace_2), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [component, value] = bif_args::<2>(reg);
    let Some(pid) = p.process().self_pid() else {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    };
    let res = crate::seq_trace::erts_seq_trace(p, pid, (component, value), true);
    if res.is_non_value() {
        return crate::native_hooks::from_raw(crate::natives::bif::bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(res.word())
}

/// `erlang:seq_trace_info/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3216 (seq_trace_info_1), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [component] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::seq_trace::info(p, component).word())
}

/// `erlang:seq_trace_print/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3229 (seq_trace_print_1), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_print_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [message] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::seq_trace::print(p, None, message).word())
}

/// `erlang:seq_trace_print/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:3248 (seq_trace_print_2), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_print_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [label, message] = bif_args::<2>(reg);
    crate::native_hooks::from_raw(crate::seq_trace::print(p, Some(label), message).word())
}

/// `erts_internal:system_monitor/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3384 (erts_internal_system_monitor_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_system_monitor_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [session] = bif_args::<1>(reg);
    let Some(session) = system_monitor::resolve(session) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(system_monitor::get(p, session.get()).word())
}

/// `erts_internal:system_monitor/3`.
// Port of erts/emulator/beam/erl_bif_trace.c:3405 (erts_internal_system_monitor_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_system_monitor_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [session, receiver, list] = bif_args::<3>(reg);
    let Some(session) = system_monitor::resolve(session) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let result = crate::erts_proc_sched_data(p, |p, esdp| {
        system_monitor::set(p, esdp, session.get(), receiver, list)
    })
    .expect("system_monitor runs on a scheduler");
    crate::native_hooks::from_raw(result.word())
}

/// `erlang:system_profile/0`.
// Port of erts/emulator/beam/erl_bif_trace.c:3757 (system_profile_0), OTP-29.1.1.
pub(crate) extern "C" fn system_profile_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(crate::natives::misc::profile_get(p).word())
}

/// `erlang:system_profile/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:3762 (system_profile_2), OTP-29.1.1.
pub(crate) extern "C" fn system_profile_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = bif_args::<2>(reg);
    crate::native_hooks::from_raw(crate::natives::misc::profile_set(p, &args).word())
}

/// `erlang:trace_delivered/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3900 (trace_delivered_1), OTP-29.1.1.
pub(crate) extern "C" fn trace_delivered_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [target] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(
        crate::erts_proc_sched_data(p, |p, esdp| {
            crate::signals::trace_delivered(p, esdp, target)
        })
        .expect("trace_delivered runs on a scheduler")
        .word(),
    )
}

fn default_session() -> SessionRef {
    crate::trace::raw::reference(erts_trace_session_0())
}

fn live_session(session: Term) -> Option<SessionRef> {
    crate::trace::term_to_session(session, false)
}

/// `erts_trace_flag2bit(flag)`: the bit of one process or port trace flag atom, `0` for any
/// other term.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_flag2bit) and erl_process.h
// (F_TRACE_FLAG: the timestamp type occupies the low 3 bits), OTP-29.1.1.
pub(crate) fn erts_trace_flag2bit(flag: Term) -> u64 {
    use crate::trace;
    let Some(flag) = flag.as_atom() else {
        return 0;
    };
    match flag {
        atoms::TIMESTAMP => trace::TIMESTAMP,
        atoms::STRICT_MONOTONIC_TIMESTAMP => trace::STRICT_MONOTONIC_TIMESTAMP,
        atoms::MONOTONIC_TIMESTAMP => trace::MONOTONIC_TIMESTAMP,
        atoms::ALL => trace::TRACEE_FLAGS,
        atoms::SEND => trace::SEND,
        atoms::RECEIVE => trace::RECEIVE,
        atoms::SET_ON_SPAWN => trace::SET_ON_SPAWN,
        atoms::PROCS => trace::PROCS,
        atoms::SET_ON_FIRST_SPAWN => trace::SET_ON_FIRST_SPAWN,
        atoms::SET_ON_LINK => trace::SET_ON_LINK,
        atoms::SET_ON_FIRST_LINK => trace::FIRST_LINK,
        atoms::RUNNING => trace::RUNNING,
        atoms::EXITING => trace::EXITING,
        atoms::GARBAGE_COLLECTION => trace::GARBAGE_COLLECTION,
        atoms::CALL => trace::CALL,
        atoms::ARITY => trace::ARITY,
        atoms::RETURN_TO => trace::RETURN_TO,
        atoms::SILENT => trace::SILENT,
        atoms::SCHEDULER_ID => trace::SCHEDULER_ID,
        atoms::RUNNING_PORTS => trace::RUNNING_PORTS,
        atoms::RUNNING_PROCS => trace::RUNNING_PROCS,
        atoms::PORTS => trace::PORTS,
        _ => 0,
    }
}

/// `erts_trace_flags(session, List, &mask, &tracer, &cpu_ts)`: sort a flag list into its
/// bits, `cpu_timestamp` and its `{tracer, _}` tuple, which only a session without a tracer
/// takes. `mask`, `tracer` and `cpu_timestamp` are written when the list names any; `false`
/// for a bad list.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_flags), OTP-29.1.1.
pub(crate) fn erts_trace_flags(
    session: &ErtsTraceSession,
    mut list: Term,
    mask: &mut u64,
    tracer: &mut ErtsTracer,
    cpu_timestamp: &mut bool,
) -> bool {
    let mut found_mask = 0;
    let mut found_tracer = ErtsTracer::nil();
    let mut found_cpu_timestamp = false;
    while let Ok(cell) = Cons::try_from(list) {
        let item = cell.head();
        let bit = erts_trace_flag2bit(item);
        if bit != 0 {
            found_mask |= bit;
        } else if item == Term::atom(atoms::CPU_TIMESTAMP) {
            found_cpu_timestamp = true;
        } else if item.classify() == TermKind::Tuple && session.tracer() == Term::NIL {
            let Some(explicit) = erts_term_to_tracer(Some(atoms::TRACER), item) else {
                return false;
            };
            found_tracer = explicit;
        } else {
            return false;
        }
        list = cell.tail();
    }
    if list != Term::NIL {
        return false;
    }
    if found_mask != 0 {
        *mask = found_mask;
    }
    if !found_tracer.is_nil() {
        *tracer = found_tracer;
    }
    if found_cpu_timestamp {
        *cpu_timestamp = true;
    }
    true
}

/// Whether the thread's CPU clock runs, as checked before `erts_cpu_timestamp` is first set.
// Port of erts/emulator/beam/erl_bif_trace.c (trace, `cpu_ts`), OTP-29.1.1.
fn cputime_works() -> bool {
    use crate::erl_time_sup::sys_get_cputime;
    let nanos = |tp: rustix::time::Timespec| tp.tv_sec * 1_000_000_000 + tp.tv_nsec;
    let start = nanos(sys_get_cputime());
    let mut stop = start;
    for _ in 0..100 {
        stop = nanos(sys_get_cputime());
    }
    start != 0 && start != stop
}

// Port of erts/emulator/beam/erl_bif_trace.c:890 (erts_internal_trace_3), OTP-29.1.1.
fn trace(
    p: &mut crate::CP<'_>,
    trace_session: &SessionRef,
    spec: Term,
    how: Term,
    flags: Term,
) -> Term {
    let process = p.proc_ptr();
    let caller = process.self_pid().expect("trace runs in a process");
    let mut mask = 0u64;
    let mut tracer = ErtsTracer::nil();
    let mut cpu_ts = false;
    if !erts_trace_flags(
        trace_session.get(),
        flags,
        &mut mask,
        &mut tracer,
        &mut cpu_ts,
    ) {
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    }
    let on = if how == Term::atom(arinsal_term::atoms::TRUE) {
        true
    } else if how == Term::atom(arinsal_term::atoms::FALSE) {
        false
    } else {
        return badarg(p);
    };
    // Port of erts/emulator/beam/erl_bif_trace.c (trace, `case am_true`): only turning flags on
    // defaults the tracer.
    if on && tracer.is_nil() {
        let session_tracer = trace_session.get().tracer();
        tracer = if session_tracer != Term::NIL {
            ErtsTracer::new(session_tracer)
        } else {
            let Some(own) = erts_term_to_tracer(Some(atoms::TRACER), caller.into()) else {
                return badarg(p);
            };
            own
        };
    }
    const MODIFIERS: u64 = crate::trace::SEND
        | crate::trace::RECEIVE
        | crate::trace::TIMESTAMP
        | crate::trace::STRICT_MONOTONIC_TIMESTAMP
        | crate::trace::MONOTONIC_TIMESTAMP
        | crate::trace::SILENT
        | crate::trace::SCHEDULER_ID;
    const PORT_FLAGS: u64 = MODIFIERS | crate::trace::RUNNING_PORTS | crate::trace::PORTS;
    let process_mask = mask & !(crate::trace::PORTS | crate::trace::RUNNING_PORTS);
    let port_mask = mask & PORT_FLAGS;
    // `cpu_timestamp` is a switch of the whole node, so only `all` takes it.
    if cpu_ts {
        if spec != Term::atom(atoms::ALL) {
            return badarg(p);
        }
        if on && !ERTS_CPU_TIMESTAMP.load(Ordering::Relaxed) {
            if !cputime_works() {
                return badarg(p);
            }
            ERTS_CPU_TIMESTAMP.store(true, Ordering::Relaxed);
        }
    }
    let matched = if let Some(pid) = Pid::from_term(spec) {
        crate::trace::start_trace(process, trace_session, pid, on, mask, &tracer)
    } else if spec.is_port() {
        // erl_bif_trace.c:978: erts_id2port_sflgs(.., ERTS_PORT_SFLGS_INVALID_LOOKUP).
        crate::port::erts_port()
            .id2port_sflgs(spec, crate::drv::SFLGS_INVALID_LOOKUP, |port| {
                crate::trace::start_port_trace(trace_session, &port, on, mask, &tracer)
            })
            .flatten()
    } else {
        // Port of erts/emulator/beam/erl_bif_trace.c:1067-1142 (erts_internal_trace_3:
        // the `pid_spec == am_*` selectors), OTP-29.1.1.
        let is = |name: Atom| spec == Term::atom(name);
        let existing = is(atoms::ALL)
            || is(atoms::EXISTING)
            || is(atoms::PORTS)
            || is(atoms::PROCESSES)
            || is(atoms::EXISTING_PORTS)
            || is(atoms::EXISTING_PROCESSES);
        let new = is(atoms::ALL)
            || is(atoms::NEW)
            || is(atoms::PORTS)
            || is(atoms::PROCESSES)
            || is(atoms::NEW_PORTS)
            || is(atoms::NEW_PROCESSES);
        if !existing && !new {
            return badarg(p);
        }
        let only_procs =
            is(atoms::PROCESSES) || is(atoms::NEW_PROCESSES) || is(atoms::EXISTING_PROCESSES);
        let only_ports = is(atoms::PORTS) || is(atoms::NEW_PORTS) || is(atoms::EXISTING_PORTS);
        let has_modifiers = mask & MODIFIERS != 0;
        let procs = !only_ports && (has_modifiers || process_mask & !MODIFIERS != 0);
        let ports = !only_procs && (has_modifiers || port_mask & !MODIFIERS != 0);
        let trace_ports_and_new = || {
            let mut matches = 0;
            if existing && ports {
                // erl_bif_trace.c (erts_set_trace_flags): erts walks the port table with
                // thread progress blocked; here each port is changed under its prt->lock.
                crate::port::erts_port().for_each(|port| {
                    if port.serialized(|| {
                        crate::trace::start_port_trace(trace_session, &port, on, mask, &tracer)
                    }) == Some(true)
                    {
                        matches += 1;
                    }
                });
            }
            if new && !only_ports && process_mask != 0 {
                crate::trace::configure_new_processes(trace_session, on, process_mask, &tracer);
            }
            if new && !only_procs && port_mask != 0 {
                crate::trace::configure_new_ports(trace_session, on, port_mask, &tracer);
            }
            matches
        };
        let matches = if existing {
            crate::erts_proc_sched_data_ref(&process, |esdp| {
                crate::erts_trace_existing(
                    esdp,
                    procs,
                    |tracee, locks, refs| {
                        crate::trace::start_tracee(
                            trace_session,
                            tracee.pid().into(),
                            refs,
                            on,
                            mask,
                            &tracer,
                            Some((esdp, tracee, locks)),
                        )
                    },
                    trace_ports_and_new,
                )
            })
            .expect("trace caller has scheduler data")
        } else {
            trace_ports_and_new()
        };
        if cpu_ts && !on {
            ERTS_CPU_TIMESTAMP.store(false, Ordering::Relaxed);
        }
        return Term::small(matches as i64).expect("matched tracee count");
    };
    let Some(matched) = matched else {
        return badarg(p);
    };
    if matched {
        return Term::small(1).expect("one matched tracee");
    }
    // Port of erts/emulator/beam/erl_bif_trace.c:1172 (already_traced), OTP-29.1.1.
    crate::utils::send_error_to_logger_str(
        process.heap.abi.group_leader,
        "** can only have one tracer per process\n",
    );
    badarg(p)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1232-1276 (trace_session_create), OTP-29.1.1.
pub(crate) fn trace_session_create(
    p: &mut crate::CP<'_>,
    name: Term,
    tracer_term: Term,
    options: Term,
) -> Term {
    let Some(name_atom) = name.as_atom() else {
        return badarg(p);
    };
    if options != Term::NIL {
        return badarg(p);
    }
    let tracer = if tracer_term == Term::atom(arinsal_term::atoms::UNDEFINED) {
        ErtsTracer::nil()
    } else {
        let Some(tracer) = erts_term_to_tracer(None, tracer_term) else {
            return badarg(p);
        };
        tracer
    };
    let (handle, weak_id) = crate::trace::create_session(name_atom, tracer);
    let reference =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).magic_ref(handle);
    let Some(weak_id) = Term::small(weak_id) else {
        return badarg(p);
    };
    let weak_ref = make_tuple(p, &[name, weak_id]);
    make_tuple(p, &[reference, weak_ref])
}

/// The flags `build_trace_flags_term` tests, in its order.
const TRACE_FLAG_ATOMS: [(u64, Atom); 21] = {
    use crate::trace;
    [
        (trace::TIMESTAMP, atoms::TIMESTAMP),
        (
            trace::STRICT_MONOTONIC_TIMESTAMP,
            atoms::STRICT_MONOTONIC_TIMESTAMP,
        ),
        (trace::MONOTONIC_TIMESTAMP, atoms::MONOTONIC_TIMESTAMP),
        (trace::SEND, atoms::SEND),
        (trace::RECEIVE, atoms::RECEIVE),
        (trace::SET_ON_SPAWN, atoms::SET_ON_SPAWN),
        (trace::CALL, atoms::CALL),
        (trace::PROCS, atoms::PROCS),
        (trace::SET_ON_FIRST_SPAWN, atoms::SET_ON_FIRST_SPAWN),
        (trace::SET_ON_LINK, atoms::SET_ON_LINK),
        (trace::FIRST_LINK, atoms::SET_ON_FIRST_LINK),
        (trace::RUNNING, atoms::RUNNING),
        (trace::EXITING, atoms::EXITING),
        (trace::GARBAGE_COLLECTION, atoms::GARBAGE_COLLECTION),
        (trace::ARITY, atoms::ARITY),
        (trace::RETURN_TO, atoms::RETURN_TO),
        (trace::SILENT, atoms::SILENT),
        (trace::SCHEDULER_ID, atoms::SCHEDULER_ID),
        (trace::PORTS, atoms::PORTS),
        (trace::RUNNING_PORTS, atoms::RUNNING_PORTS),
        (trace::RUNNING_PROCS, atoms::RUNNING_PROCS),
    ]
};

/// The words of [`build_trace_flags_term`]'s list (its `szp` pass).
fn trace_flags_size(trace_flags: u64) -> usize {
    2 * TRACE_FLAG_ATOMS
        .iter()
        .filter(|(flag, _)| trace_flags & flag != 0)
        .count()
}

/// `build_trace_flags_term`: the atoms of the set flags, each consed onto the ones before, for
/// a process and a port alike.
// Port of erts/emulator/beam/erl_bif_trace.c (build_trace_flags_term), OTP-29.1.1.
fn build_trace_flags_term<H: HeapAlloc + ?Sized>(
    hp: &mut TermBuilder<'_, H>,
    trace_flags: u64,
) -> Term {
    TRACE_FLAG_ATOMS
        .iter()
        .filter(|(flag, _)| trace_flags & flag != 0)
        .fold(Term::NIL, |res, &(_, name)| hp.cons(Term::atom(name), res))
}

/// [`build_trace_flags_term`] on the caller's heap.
fn trace_flags_term(p: &mut crate::CP<'_>, trace_flags: u64) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    build_trace_flags_term(&mut TermBuilder::new(&mut heap), trace_flags)
}

/// The tracer of a `trace_info` reply: `[]` without one.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_tracee: erts_build_tracer_to_term,
// `if (res == am_false) res = NIL`), OTP-29.1.1.
fn trace_tracer_term(p: &mut crate::CP<'_>, tracer: ErtsTracer) -> Term {
    if tracer.is_nil() {
        return Term::NIL;
    }
    erts_tracer_to_term(
        &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
        tracer.word(),
    )
}

/// `erts_make_trace_session_weak_ref(s, &hp)` consed onto `list`: `[{Name, WeakId} | list]`,
/// where session 0 has the id `default`.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_make_trace_session_weak_ref), OTP-29.1.1.
fn cons_session_weak_ref<H: HeapAlloc + ?Sized>(
    hp: &mut TermBuilder<'_, H>,
    (name, weak_id): (Atom, i64),
    list: Term,
) -> Term {
    let weak_id = if weak_id < 0 {
        Term::atom(atoms::DEFAULT)
    } else {
        Term::make_small(weak_id)
    };
    let weak_ref = hp.tuple2(Term::atom(name), weak_id);
    hp.cons(weak_ref, list)
}

/// `trace:session_info/1` of an atom: the sessions that have it on, consed onto the caller's
/// heap while the session list is walked, so session 0 ends up last.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_sessions), OTP-29.1.1.
fn trace_info_sessions(p: &mut crate::CP<'_>, what: Atom, key: Term) -> Term {
    if key != Term::atom(atoms::SESSION) {
        return badarg(p);
    }
    let on: fn(&ErtsTraceSession, Atom) -> bool = match what {
        atoms::ANY => |_, _| true,
        atoms::ON_LOAD => |s, _| s.on_load.with(|on_load| on_load.is_on),
        atoms::SEND | atoms::RECEIVE => crate::trace::event_is_on,
        atoms::NEW_PROCESSES | atoms::NEW => |s, _| s.new_procs_trace_flags() != 0,
        atoms::NEW_PORTS => |s, _| s.new_ports_trace_flags() != 0,
        _ => return badarg_ext(p, Term::atom(atoms::BADOPT)),
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut hp = TermBuilder::new(&mut heap);
    let mut list = Term::NIL;
    crate::trace::walk_sessions(|s| {
        if on(s, what) {
            list = cons_session_weak_ref(&mut hp, (s.name_atom(), s.weak_id()), list);
        }
        true
    });
    hp.tuple2(Term::atom(atoms::SESSION), list)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1438-1485 (trace_info), OTP-29.1.1.
fn trace_info(
    p: &mut crate::CP<'_>,
    trace_session: Option<&SessionRef>,
    what: Term,
    key: Term,
    continued: &mut bool,
) -> Term {
    if let Some(session) = trace_session {
        if what == Term::atom(atoms::ON_LOAD) {
            trace_info_on_load(p, session.key(), key)
        } else if what == Term::atom(atoms::SEND) || what == Term::atom(atoms::RECEIVE) {
            trace_info_event(p, session, what, key)
        } else if what == Term::atom(atoms::SYSTEM) && key == Term::atom(atoms::ALL) {
            system_monitor::make_result(p, session.get(), what)
        } else if what.is_atom()
            || what.classify() == TermKind::Pid
            || what.classify() == TermKind::Port
        {
            trace_info_pid(p, Some(session), what, key)
        } else if what.classify() == TermKind::Tuple {
            trace_info_func(p, session, what, key, continued)
        } else {
            badarg_ext(p, Term::atom(atoms::BADOPT))
        }
    } else if let Some(what) = what.as_atom() {
        trace_info_sessions(p, what, key)
    } else if what.classify() == TermKind::Pid || what.classify() == TermKind::Port {
        trace_info_pid(p, None, what, key)
    } else if what.classify() == TermKind::Tuple {
        trace_info_func_sessions(p, what, key)
    } else {
        badarg_ext(p, Term::atom(atoms::BADOPT))
    }
}

/// `trace_info(send | receive, match_spec)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_event), OTP-29.1.1.
fn trace_info_event(p: &mut crate::CP<'_>, session: &SessionRef, event: Term, key: Term) -> Term {
    if key != Term::atom(atoms::MATCH_SPEC) {
        return badarg(p);
    }
    let event = event.as_atom().expect("trace_info passes send or receive");
    let (enabled, match_spec) = crate::trace::event_match_spec(session.key(), event);
    let retval = if !enabled {
        Term::atom(atoms::FALSE)
    } else if let Some(match_spec) = match_spec {
        copy_source(p, &match_spec)
    } else {
        Term::atom(atoms::TRUE)
    };
    make_tuple(p, &[key, retval])
}

/// The weak refs of the live sessions a tracee has a ref of, newest ref consed first.
// Port of erts/emulator/beam/erl_bif_trace.c (build_trace_sessions_term), OTP-29.1.1.
fn build_trace_sessions_term<H: HeapAlloc + ?Sized>(
    hp: &mut TermBuilder<'_, H>,
    refs: &crate::trace::TracerRefs,
) -> Term {
    refs.iter()
        .filter(|r| r.session.is_alive())
        .fold(Term::NIL, |list, r| {
            cons_session_weak_ref(hp, (r.session.name_atom(), r.session.weak_id()), list)
        })
}

/// The argument owned by a queued trace-info RPC.
// Port of erts/emulator/beam/erl_bif_trace.c:1580 (ErtsTraceInfoProcReq), OTP-29.1.1.
pub(crate) struct ErtsTraceInfoProcReq {
    key: Term,
    session: Option<SessionRef>,
}

// Port of erts/emulator/beam/erl_bif_trace.c:1667-1770 (trace_info_pid), OTP-29.1.1.
fn trace_info_pid(
    p: &mut crate::CP<'_>,
    session: Option<&SessionRef>,
    pid_spec: Term,
    key: Term,
) -> Term {
    let session_key = session.map_or(0, SessionRef::key);
    let mut tracer = ErtsTracer::nil();
    let mut trace_flags = 0;
    let mut res_term = Term::NON_VALUE;
    if pid_spec == Term::atom(atoms::NEW) || pid_spec == Term::atom(atoms::NEW_PROCESSES) {
        (trace_flags, tracer) = crate::trace::new_process_tracing(session_key);
    } else if pid_spec == Term::atom(atoms::NEW_PORTS) {
        (trace_flags, tracer) = crate::trace::new_port_tracing(session_key);
    } else if pid_spec.is_port() {
        if session.is_some() {
            let Some((flags, port_tracer)) = crate::trace::port_tracer_ref(session_key, pid_spec)
            else {
                return Term::atom(atoms::UNDEFINED);
            };
            trace_flags = flags;
            tracer = port_tracer;
        } else {
            let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
            let list = crate::port::erts_port().id2port_sflgs(
                pid_spec,
                crate::drv::SFLGS_INVALID_LOOKUP,
                |port| {
                    port.tracee().with(port, |refs| {
                        build_trace_sessions_term(&mut TermBuilder::new(&mut heap), refs)
                    })
                },
            );
            let Some(list) = list else {
                return Term::atom(atoms::UNDEFINED);
            };
            res_term = list;
        }
    } else if let Some(pid) = Pid::from_term(pid_spec) {
        return trace_info_proc(p, session, pid, key);
    } else if pid_spec.classify() == TermKind::Pid
        && crate::node_tables::external_dist_entry(pid_spec).is_some_and(|dep| dep.is_this())
    {
        return Term::atom(atoms::UNDEFINED);
    } else {
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    }
    if key == Term::atom(atoms::FLAGS) && session.is_some() {
        res_term = trace_flags_term(p, trace_flags);
    } else if key == Term::atom(atoms::TRACER) && session.is_some() {
        res_term = trace_tracer_term(p, tracer);
    } else if key == Term::atom(atoms::SESSION) && session.is_none() {
        debug_assert!(matches!(
            res_term.classify(),
            TermKind::List | TermKind::Nil
        ));
    } else {
        return badarg(p);
    }
    make_tuple(p, &[key, res_term])
}

/// The internal-pid branch of `trace_info_pid`: the key check, then the RPC to the tracee.
// Port of erts/emulator/beam/erl_bif_trace.c:1709-1737 (trace_info_pid,
// `is_internal_pid(pid_spec)`), OTP-29.1.1.
fn trace_info_proc(
    p: &mut crate::CP<'_>,
    session: Option<&SessionRef>,
    pid: Pid,
    key: Term,
) -> Term {
    if session.is_some() {
        if key != Term::atom(atoms::FLAGS) && key != Term::atom(atoms::TRACER) {
            return badarg(p);
        }
    } else if key != Term::atom(atoms::SESSION) {
        return badarg(p);
    }
    let request = ErtsTraceInfoProcReq {
        key,
        session: session.cloned(),
    };
    let reference = crate::process::erts_proc_sig_send_rpc_request(
        p.as_ptr(),
        pid,
        true,
        trace_info_tracee,
        Some(crate::process::RpcArg::TraceInfo(request)),
    );
    let Some(reference) = reference else {
        return Term::atom(atoms::UNDEFINED);
    };
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    erts_bif_prep_trap(
        p,
        reg,
        crate::natives::bif::await_result_export(),
        &[reference],
    );
    Term::NON_VALUE
}

// Port of erts/emulator/beam/erl_bif_trace.c:1586 (trace_info_tracee), OTP-29.1.1.
fn trace_info_tracee(
    c_p: *mut Process,
    arg: Option<crate::process::RpcArg>,
    reds: Option<&mut i32>,
    heap: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    use arinsal_term::message::MessageHeapBlock;
    let Some(crate::process::RpcArg::TraceInfo(ErtsTraceInfoProcReq { key, session })) = arg else {
        unreachable!("trace-info RPC owns its request");
    };
    *reds.expect("trace-info RPC counts reductions") = 1;
    let c_p = crate::CP::bif_p(c_p.cast()).proc_ptr();
    if c_p.proc_state().load(Ordering::Acquire) & crate::psflg::EXITING != 0 {
        return Term::atom(atoms::UNDEFINED);
    }
    let (mut fragment, value) = if let Some(session) = session {
        let (flags, tracer) = crate::trace::trace_info_tracee(&c_p, session.key());
        if key == Term::atom(atoms::FLAGS) {
            let mut fragment = MessageHeapBlock::with_words(3 + trace_flags_size(flags));
            let value = build_trace_flags_term(&mut TermBuilder::new(&mut fragment), flags);
            (fragment, value)
        } else {
            let mut scratch = arinsal_term::VecHeap::new();
            let tracer = if tracer.is_nil() {
                Term::NIL
            } else {
                erts_tracer_to_term(&mut scratch, tracer.word())
            };
            let words = arinsal_term::size_object(tracer);
            let mut fragment = MessageHeapBlock::with_words(3 + words);
            let value = TermBuilder::new(&mut fragment).copy_struct(tracer, words);
            (fragment, value)
        }
    } else {
        crate::trace::raw::with_tracee_refs(&c_p, |refs| {
            let live = refs.iter().filter(|r| r.session.is_alive()).count();
            let mut fragment = MessageHeapBlock::with_words(3 + 5 * live);
            let list = build_trace_sessions_term(&mut TermBuilder::new(&mut fragment), refs);
            (fragment, list)
        })
    };
    let result = TermBuilder::new(&mut fragment).tuple2(key, value);
    *heap.expect("trace-info RPC returns a fragment") = Some(fragment);
    result
}

/// `trace_info({M,F,A}, Key)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c:1921-1995 (trace_info_func) and 2132-2290
// (trace_info_func_epilogue), OTP-29.1.1.
fn trace_info_func(
    p: &mut crate::CP<'_>,
    session: &SessionRef,
    func_spec: Term,
    key: Term,
    continued: &mut bool,
) -> Term {
    use trace_bp::{WANT_COUNT, WANT_MEMORY, WANT_META, WANT_TIME, WANT_TRACE};
    let Some(mfa) = get_mfa_tuple(func_spec) else {
        return badarg(p);
    };
    let want = match key.as_atom() {
        Some(atoms::TRACED | atoms::MATCH_SPEC) => WANT_TRACE,
        Some(atoms::META | atoms::META_MATCH_SPEC) => WANT_META,
        Some(atoms::CALL_COUNT) => WANT_COUNT,
        Some(atoms::CALL_TIME) => WANT_TIME,
        Some(atoms::CALL_MEMORY) => WANT_MEMORY,
        Some(atoms::ALL) => WANT_TRACE | WANT_META | WANT_COUNT | WANT_TIME | WANT_MEMORY,
        _ => return badarg(p),
    };
    let item = key;
    let local = trace_bp::erts_find_local_func(&mfa);
    let export = export_info(&mfa);
    let info = trace_bp::function_info(session.get(), local, export, want);
    if local.is_none() && info.got == 0 {
        return make_tuple(p, &[item, Term::atom(arinsal_term::atoms::UNDEFINED)]);
    }
    if info.counters_active {
        let local = local.expect("call time and memory are local breakpoints");
        trace_bp::prepare_timem_info(session.get(), local, want);
        trace_info_trap(p, session.clone(), mfa, local, item, want);
        *continued = true;
        return Term::NON_VALUE;
    }
    trace_info_func_epilogue(p, item, info)
}

/// `trace_info({M,F,A}, session)` without a session: the sessions tracing the function.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_func_sessions,
// function_traced_by_sessions), OTP-29.1.1.
fn trace_info_func_sessions(p: &mut crate::CP<'_>, func_spec: Term, key: Term) -> Term {
    let mfa = get_mfa_tuple(func_spec);
    let Some(mfa) = mfa.filter(|_| key == Term::atom(atoms::SESSION)) else {
        return badarg(p);
    };
    let local = trace_bp::erts_find_local_func(&mfa);
    let export = export_info(&mfa);
    // function_traced_by_sessions: the export's breakpoints, then the function's, on one list.
    let Some(local) = local else {
        return make_tuple(p, &[key, Term::atom(atoms::UNDEFINED)]);
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut hp = TermBuilder::new(&mut heap);
    let mut list = Term::NIL;
    for ci in export.into_iter().chain([local]) {
        trace_bp::erts_make_bp_session_list(ci, |weak_ref| {
            list = cons_session_weak_ref(&mut hp, weak_ref, list);
        });
    }
    make_tuple(p, &[Term::atom(atoms::SESSION), list])
}

/// `copy_object(MatchSetGetSource(ms), p)`.
// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_func_epilogue, trace_info_on_load,
// trace_info_event), OTP-29.1.1.
fn copy_source(p: &mut crate::CP<'_>, spec: &MatchProgram) -> Term {
    arinsal_term::copy_term(
        spec.source(),
        &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
    )
}

// Port of erts/emulator/beam/erl_bif_trace.c:2132 (trace_info_func_epilogue), OTP-29.1.1.
fn trace_info_func_epilogue(
    p: &mut crate::CP<'_>,
    item: Term,
    info: trace_bp::FunctionInfo,
) -> Term {
    use trace_bp::{GOT_COUNT, GOT_GLOBAL, GOT_LOCAL, GOT_MEMORY, GOT_META, GOT_TIME};
    if info.got == 0 {
        return make_tuple(p, &[item, Term::atom(arinsal_term::atoms::FALSE)]);
    }
    let (traced, mut match_spec) = if info.got & GOT_GLOBAL != 0 {
        (Term::atom(arinsal_term::atoms::GLOBAL), Term::NIL)
    } else if info.got & GOT_LOCAL != 0 {
        (Term::atom(arinsal_term::atoms::LOCAL), Term::NIL)
    } else {
        (
            Term::atom(arinsal_term::atoms::FALSE),
            Term::atom(arinsal_term::atoms::FALSE),
        )
    };
    if let Some(spec) = &info.local_ms {
        match_spec = copy_source(p, spec);
    }
    let tracer_term = |p: &mut crate::CP<'_>, tracer: ErtsTracer| {
        if tracer.is_nil() {
            Term::atom(arinsal_term::atoms::FALSE)
        } else {
            trace_tracer_term(p, tracer)
        }
    };
    let meta_match_spec = |p: &mut crate::CP<'_>| -> Term {
        if info.got & GOT_META == 0 {
            return Term::atom(arinsal_term::atoms::FALSE);
        }
        match &info.meta_ms {
            Some(spec) => copy_source(p, spec),
            None => Term::NIL,
        }
    };
    let call_count = |p: &mut crate::CP<'_>| {
        if info.got & GOT_COUNT == 0 {
            return Term::atom(arinsal_term::atoms::FALSE);
        }
        arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
            .int_from_i64(info.count as i64)
    };
    // Port of erts/emulator/beam/beam_bp.c:1664-1736 (erts_build_timem_info).
    let call_time = |p: &mut crate::CP<'_>| -> Term {
        let Some(entries) = info.time.as_ref().filter(|_| info.got & GOT_TIME != 0) else {
            return Term::atom(arinsal_term::atoms::FALSE);
        };
        let mut tuples = Vec::new();
        for (pid, count, nanos) in entries.iter().rev() {
            let micros = nanos / 1000;
            let tuple = make_tuple(
                p,
                &[
                    pid.to_term().expect("a traced pid is a term"),
                    Term::small(*count).expect("a call count is a small"),
                    Term::small(micros / 1_000_000).expect("seconds are a small"),
                    Term::small(micros % 1_000_000).expect("microseconds are a small"),
                ],
            );
            tuples.push(tuple);
        }
        make_list(p, tuples)
    };
    let call_memory = |p: &mut crate::CP<'_>| -> Term {
        let Some(entries) = info.memory.as_ref().filter(|_| info.got & GOT_MEMORY != 0) else {
            return Term::atom(arinsal_term::atoms::FALSE);
        };
        let mut tuples = Vec::new();
        for (pid, count, words) in entries.iter().rev() {
            let words =
                arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
                    .int_from_i64(*words);
            let tuple = make_tuple(
                p,
                &[
                    pid.to_term().expect("a traced pid is a term"),
                    Term::small(*count).expect("a call count is a small"),
                    words,
                ],
            );
            tuples.push(tuple);
        }
        make_list(p, tuples)
    };
    let value = match item.as_atom().expect("trace_info_func validated the key") {
        atoms::TRACED => traced,
        atoms::MATCH_SPEC => match_spec,
        atoms::META => {
            // Backwards compatibility: no meta tracer is `[]`.
            match tracer_term(p, info.meta.clone()) {
                term if term == Term::atom(arinsal_term::atoms::FALSE) => Term::NIL,
                term => term,
            }
        }
        atoms::META_MATCH_SPEC => meta_match_spec(p),
        atoms::CALL_COUNT => call_count(p),
        atoms::CALL_TIME => call_time(p),
        atoms::CALL_MEMORY => call_memory(p),
        atoms::ALL => {
            let meta = tracer_term(p, info.meta.clone());
            let meta_match_spec = meta_match_spec(p);
            let call_count = call_count(p);
            let call_time = call_time(p);
            let call_memory = call_memory(p);
            let entries = [
                (atoms::TRACED, traced),
                (atoms::MATCH_SPEC, match_spec),
                (atoms::META, meta),
                (atoms::META_MATCH_SPEC, meta_match_spec),
                (atoms::CALL_MEMORY, call_memory),
                (atoms::CALL_TIME, call_time),
                (atoms::CALL_COUNT, call_count),
            ];
            let mut pairs = Vec::new();
            for (key, value) in entries {
                pairs.push(make_tuple(p, &[Term::atom(key), value]));
            }
            make_list(p, pairs)
        }
        _ => unreachable!("trace_info_func validated the key"),
    };
    make_tuple(p, &[item, value])
}

// Port of erts/emulator/beam/erl_bif_trace.c:1890 (get_mfa_tuple), OTP-29.1.1.
fn get_mfa_tuple(spec: Term) -> Option<ErtsCodeMfa> {
    let (3, [module, function, arity]) = crate::natives::raw::tuple_prefix::<3>(spec)? else {
        return None;
    };
    module.as_atom()?;
    function.as_atom()?;
    Some(ErtsCodeMfa {
        module: crate::native_hooks::raw(module),
        function: crate::native_hooks::raw(function),
        arity: arity.as_small()? as usize,
    })
}

/// `trace_info(on_load, Key)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c:2292-2420 (trace_info_on_load), OTP-29.1.1.
fn trace_info_on_load(p: &mut crate::CP<'_>, session: u64, item: Term) -> Term {
    let off =
        |p: &mut crate::CP<'_>| make_tuple(p, &[item, Term::atom(arinsal_term::atoms::FALSE)]);
    let Some(session) = crate::trace::session_object(session) else {
        return off(p);
    };
    session.get().on_load.with(|state| {
        if state.is_on {
            on_load_info(p, state, item)
        } else {
            off(p)
        }
    })
}

fn on_load_info(p: &mut crate::CP<'_>, state: &trace_bp::OnLoadPattern, item: Term) -> Term {
    let flags = state.flags;
    let source = |p: &mut crate::CP<'_>, spec: &Option<MatchProgram>| match spec {
        Some(spec) => copy_source(p, spec),
        None => Term::NIL,
    };
    let traced = if !flags.breakpoint {
        Term::atom(arinsal_term::atoms::GLOBAL)
    } else if flags.local {
        Term::atom(arinsal_term::atoms::LOCAL)
    } else {
        Term::atom(arinsal_term::atoms::FALSE)
    };
    let bool_atom = |value: bool| {
        Term::atom(if value {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })
    };
    let value = match item.as_atom() {
        Some(atoms::TRACED) => traced,
        Some(atoms::MATCH_SPEC) => {
            if !flags.breakpoint || flags.local {
                source(p, &state.match_spec)
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some(atoms::META) => {
            if flags.meta {
                if state.meta_tracer.is_nil() {
                    Term::atom(arinsal_term::atoms::FALSE)
                } else {
                    trace_tracer_term(p, state.meta_tracer.clone())
                }
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some(atoms::META_MATCH_SPEC) => {
            if flags.meta {
                source(p, &state.meta_match_spec)
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some(atoms::CALL_COUNT) => bool_atom(flags.call_count),
        Some(atoms::CALL_TIME) => bool_atom(flags.call_time),
        Some(atoms::CALL_MEMORY) => bool_atom(flags.call_memory),
        Some(atoms::ALL) => {
            let mut match_spec = if flags.local || !flags.breakpoint {
                Term::NIL
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            if state.match_spec.is_some() {
                match_spec = source(p, &state.match_spec);
            }
            let mut meta_match_spec = if flags.meta {
                Term::NIL
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            if state.meta_match_spec.is_some() {
                meta_match_spec = source(p, &state.meta_match_spec);
            }
            let meta = if flags.meta && !state.meta_tracer.is_nil() {
                trace_tracer_term(p, state.meta_tracer.clone())
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            let entries = [
                (atoms::TRACED, traced),
                (atoms::MATCH_SPEC, match_spec),
                (atoms::META, meta),
                (atoms::META_MATCH_SPEC, meta_match_spec),
                (atoms::CALL_COUNT, bool_atom(flags.call_count)),
            ];
            let mut pairs = Vec::new();
            for (key, value) in entries {
                pairs.push(make_tuple(p, &[Term::atom(key), value]));
            }
            make_list(p, pairs)
        }
        _ => return badarg(p),
    };
    make_tuple(p, &[item, value])
}

// Port of erts/emulator/beam/erl_bif_trace.c:335 (trace_pattern), OTP-29.1.1.
fn trace_pattern(
    p: &mut crate::CP<'_>,
    session: SessionRef,
    spec: Term,
    pattern: Term,
    flags: Term,
) -> Term {
    let result = stage_trace_pattern(p, &session, spec, pattern, flags);
    if let Some((matches, Some(finish))) = result {
        start_smp_bp_finisher(p.proc_ptr(), finish);
        erts_bif_yield_return(p, matches);
        return Term::NON_VALUE;
    }
    release_code_mod_permission();
    match result {
        Some((matches, _)) => matches,
        // `p->freason` is set by the failed staging.
        None => Term::NON_VALUE,
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c:335-507 (trace_pattern staging), OTP-29.1.1.
fn stage_trace_pattern(
    p: &mut crate::CP<'_>,
    trace_session: &SessionRef,
    mfa_spec: Term,
    pattern: Term,
    flaglist: Term,
) -> Option<(Term, Option<FinishBp>)> {
    use crate::trace_bp::TracePatternFlags;
    let session = trace_session.key();
    // `p->fvalue` names the failing argument; `goto error` raises `freason | EXF_HAS_EXT_INFO`.
    let error = |p: &mut crate::CP<'_>, freason: u64, fvalue: Atom| {
        let exc = &mut p.heap_mut().abi.exc;
        exc.fvalue = Term::atom(fvalue).word();
        exc.freason = freason | arinsal_term::exc::EXF_HAS_EXT_INFO;
        None
    };
    let badarg_with =
        |p: &mut crate::CP<'_>, fvalue: Atom| error(p, arinsal_term::exc::EXC_BADARG, fvalue);
    let session_tracer_nil =
        crate::trace::session_tracer(session).is_none_or(|tracer| tracer == Term::NIL);
    let mut flags = TracePatternFlags::off();
    let mut is_global = false;
    let mut meta_tracer = ErtsTracer::nil();
    let mut l = flaglist;
    while let Ok(cell) = Cons::try_from(l) {
        let flag = cell.head();
        l = cell.tail();
        if flag.classify() == TermKind::Tuple && session_tracer_nil {
            let Some(tracer) = erts_term_to_tracer(Some(atoms::META), flag) else {
                return badarg_with(p, atoms::BADOPT);
            };
            meta_tracer = tracer;
            flags.breakpoint = true;
            flags.meta = true;
            continue;
        }
        match flag.as_atom() {
            Some(atoms::LOCAL) if !is_global => {
                flags.breakpoint = true;
                flags.local = true;
            }
            Some(atoms::META) if !is_global => {
                flags.breakpoint = true;
                flags.meta = true;
                if meta_tracer.is_nil() {
                    let session_tracer =
                        crate::trace::session_tracer(session).filter(|&tracer| tracer != Term::NIL);
                    if let Some(tracer) = session_tracer {
                        meta_tracer = ErtsTracer::new(tracer);
                    } else {
                        let caller = p
                            .process()
                            .self_pid()
                            .expect("trace_pattern runs in a process");
                        // `erts_term_to_tracer(THE_NON_VALUE, p->common.id)`.
                        let Some(own) = erts_term_to_tracer(None, caller.into()) else {
                            return badarg_with(p, atoms::BADOPT);
                        };
                        meta_tracer = own;
                    }
                }
            }
            Some(atoms::GLOBAL) if !flags.breakpoint => is_global = true,
            Some(atoms::CALL_COUNT) if !is_global => {
                flags.breakpoint = true;
                flags.call_count = true;
            }
            Some(atoms::CALL_TIME) if !is_global => {
                flags.breakpoint = true;
                flags.call_time = true;
            }
            Some(atoms::CALL_MEMORY) if !is_global => {
                flags.breakpoint = true;
                flags.call_memory = true;
            }
            _ => return badarg_with(p, atoms::BADOPT),
        }
    }
    if l != Term::NIL {
        return badarg_with(p, atoms::BADOPT);
    }
    // Check and compile the match specification.
    let mut match_spec = None;
    let on = if pattern == Term::atom(atoms::FALSE) {
        BreakOp::Nop
    } else if pattern == Term::NIL || pattern == Term::atom(atoms::TRUE) {
        // Shortway of specifying [{'_', [], []}].
        BreakOp::Set
    } else if pattern == Term::atom(atoms::RESTART) {
        BreakOp::Restart
    } else if pattern == Term::atom(atoms::PAUSE) {
        BreakOp::Pause
    } else {
        match MatchProgram::erts_match_set_compile_trace(pattern, session, mfa_spec) {
            Ok(program) => match_spec = Some(program),
            Err(crate::db::EtsError::SystemLimit) => {
                return error(p, arinsal_term::exc::EXC_SYSTEM_LIMIT, atoms::MATCH_SPEC);
            }
            Err(_) => return badarg_with(p, atoms::MATCH_SPEC),
        }
        BreakOp::Set
    };
    if match_spec.is_some()
        && !flags.local
        && !flags.meta
        && (flags.call_count || flags.call_time || flags.call_memory)
    {
        // A match prog is not allowed with just call_count, call_time or call_memory.
        return badarg_with(p, atoms::CALL_COUNT);
    }
    // Check the MFA specification.
    if mfa_spec == Term::atom(atoms::ON_LOAD) {
        crate::trace_bp::change_on_load(trace_session, on, flags, match_spec, &meta_tracer);
        Some((Term::small(0).expect("zero matches"), None))
    } else if mfa_spec.classify() == TermKind::Tuple {
        let Some((mfa, specified)) = trace_bp::get_bp_mfa(mfa_spec) else {
            return badarg_with(p, atoms::NONE);
        };
        let (count, finish) = erts_set_trace_pattern(
            trace_session,
            &mfa,
            specified,
            match_spec.as_ref(),
            match_spec.as_ref(),
            on,
            flags,
            &meta_tracer,
        );
        Some((
            Term::small(count as i64).expect("matched function count"),
            Some(finish),
        ))
    } else if let Some(event) = mfa_spec.as_atom() {
        if is_global || flags.breakpoint || matches!(on, BreakOp::Restart | BreakOp::Pause) {
            return badarg_with(p, atoms::NONE);
        }
        stage_trace_event_pattern(trace_session, event, match_spec, on)
            .or_else(|| badarg_with(p, atoms::NONE))
    } else {
        badarg_with(p, atoms::NONE)
    }
}

/// Stage a `send` or `receive` pattern; `None` (`-1`) for any other event atom.
// Port of erts/emulator/beam/erl_bif_trace.c:2800-2828 (stage_trace_event_pattern),
// OTP-29.1.1.
fn stage_trace_event_pattern(
    trace_session: &SessionRef,
    event: Atom,
    match_spec: Option<MatchProgram>,
    on: BreakOp,
) -> Option<(Term, Option<FinishBp>)> {
    if !matches!(event, atoms::SEND | atoms::RECEIVE) {
        return None;
    }
    let on = !matches!(on, BreakOp::Nop);
    crate::trace::stage_trace_event_pattern(trace_session, event, match_spec, on);
    let finish = FinishBp::new(trace_session.clone(), on, false, false);
    Some((Term::small(1).expect("one matched event"), Some(finish)))
}

/// Stage the local and export matches of one session's trace pattern.
// Port of erts/emulator/beam/erl_bif_trace.c:2621 (erts_set_trace_pattern), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The arguments of erts_set_trace_pattern.
pub(crate) fn erts_set_trace_pattern(
    session: &SessionRef,
    mfa: &ErtsCodeMfa,
    specified: usize,
    match_spec: Option<&MatchProgram>,
    meta_match_spec: Option<&MatchProgram>,
    on: BreakOp,
    trace_flags: trace_bp::TracePatternFlags,
    meta_tracer: &ErtsTracer,
) -> (usize, FinishBp) {
    let mut finish = FinishBp::new(
        session.clone(),
        on != BreakOp::Nop,
        trace_flags.breakpoint,
        !trace_flags.breakpoint,
    );
    finish.functions = trace_bp::erts_bp_match_functions(mfa, specified, false);
    finish.exports = trace_bp::erts_bp_match_export(mfa, specified);
    trace_bp::stage_trace_pattern(
        session.get(),
        &finish.functions,
        &finish.exports,
        match_spec,
        meta_match_spec,
        on,
        trace_flags,
        meta_tracer,
    );
    let count = if trace_flags.breakpoint {
        finish.functions.len()
    } else {
        finish.exports.len()
    };
    (count, finish)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1810-1816 (function_is_traced), OTP-29.1.1.
fn export_info(mfa: &ErtsCodeMfa) -> Option<usize> {
    let ix = erts_active_code_ix();
    let export = crate::export::find_export_entry(mfa, ix)?;
    (crate::export::is_export_trampoline_active(export, ix)
        && crate::export::has_export_breakpoint(export))
    .then_some(std::ptr::from_ref(&export.info) as usize)
}

/// Apply the session's on-load configuration while code loading blocks thread progress.
// Port of erts/emulator/beam/beam_bif_load.c:944 (set_on_load_trace_pattern), OTP-29.1.1.
pub(crate) fn set_on_load_trace_pattern(module: arinsal_term::Atom) {
    let mfa = ErtsCodeMfa {
        module: crate::native_hooks::raw(Term::atom(module)),
        function: 0,
        arity: 0,
    };
    crate::trace::walk_sessions(|session| {
        session.on_load.with(|pattern| {
            if pattern.is_on {
                let (_, mut finish) = erts_set_trace_pattern(
                    &crate::trace::raw::reference(session),
                    &mfa,
                    1,
                    pattern.match_spec.as_ref(),
                    pattern.meta_match_spec.as_ref(),
                    BreakOp::Set,
                    pattern.flags,
                    &pattern.meta_tracer,
                );
                while finish.finish_breakpointing() {}
            }
        });
        true
    });
}
