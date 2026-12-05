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
use crate::natives::bif::{bif_badarg_with_cause, bif_error, erts_bif_prep_trap};
use crate::natives::proc::{list, tuple2};
use crate::process::Runtime;
use crate::trace::raw::SessionRef;
use crate::trace_bp::{self, BpFunction, BreakOp, TimemSnapshot};
use crate::{Pid, ProcRef};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{
    ErtsCodeMfa, ExportEntry, MagicBin, Term, TermBuilder, TermKind, atoms, global_atoms,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

#[path = "erl_bif_trace/raw.rs"]
mod raw;
use raw::{FINISH_BP, TRACE_INFO_STATE};

mod system_monitor;

static TRACE_INFO_FINISH_EXPORT: OnceLock<ExportEntry> = OnceLock::new();
// Port of erts/emulator/beam/erl_bif_trace.c (erts_bif_trace_init), OTP-29.1.1.
static ERTS_TRACE_SESSION_0: OnceLock<crate::trace::ErtsTraceSession> = OnceLock::new();
static ERTS_TRACE_SESSION_LIST_LOCK: OnceLock<crate::trace::raw::TraceSessionList> =
    OnceLock::new();
pub(crate) static ERTS_NEW_PROCS_TRACE_CNT: AtomicU64 = AtomicU64::new(0);
pub(crate) static ERTS_NEW_PORTS_TRACE_CNT: AtomicU64 = AtomicU64::new(0);
pub(crate) static ERTS_TRACE_CLEANER_LISTS: crate::trace::raw::TraceCleanerLists =
    crate::trace::raw::TraceCleanerLists::new();

/// Set up the legacy trace session and the private trace-info epilogue.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_bif_trace_init), OTP-29.1.1.
pub(crate) fn erts_bif_trace_init() {
    ERTS_TRACE_SESSION_0.get_or_init(crate::trace::ErtsTraceSession::legacy);
    ERTS_TRACE_SESSION_LIST_LOCK.get_or_init(crate::trace::raw::TraceSessionList::new);
    crate::bif_traps::init_hidden_export(
        &TRACE_INFO_FINISH_EXPORT,
        "erlang",
        "trace_info_finish",
        1,
        crate::bif_table::bif!(bif_trace_info_finish_trap),
    );
}

/// The legacy session is also the head of the global session list.
pub(crate) fn erts_trace_session_0() -> &'static crate::trace::ErtsTraceSession {
    ERTS_TRACE_SESSION_0
        .get()
        .expect("erts_bif_trace_init has run")
}

/// The lock protecting the intrusive links of the trace-session list.
pub(crate) fn erts_trace_session_list_lock() -> &'static crate::trace::raw::TraceSessionList {
    ERTS_TRACE_SESSION_LIST_LOCK
        .get()
        .expect("erts_bif_trace_init has run")
}

/// The cleaner process retained when `erl_start` creates system processes.
// Port of erts/emulator/beam/erl_bif_trace.c (erts_trace_cleaner) and erl_init.c (erl_start).
pub(crate) static ERTS_TRACE_CLEANER: OnceLock<ProcRef> = OnceLock::new();

/// `erts_trace_cleaner:check/0`.
// Port of erts/emulator/beam/erl_bif_trace.c:605 (erts_trace_cleaner_check_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_trace_cleaner_check_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    Term::atom(if crate::trace::trace_cleaner_check() {
        atoms::TRUE
    } else {
        atoms::FALSE
    })
    .word()
}

/// `erts_trace_cleaner:send_trace_clean_signal/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:650
// (erts_trace_cleaner_send_trace_clean_signal_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_trace_cleaner_send_trace_clean_signal_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [to] = bif_args::<1>(reg);
    let pid = crate::proc_create::raw::bif_process_fields(c_p).pid();
    if ERTS_TRACE_CLEANER
        .get()
        .expect("trace cleaner is running")
        .pid()
        != pid
    {
        return crate::natives::bif::bif_error(c_p, arinsal_term::exc::EXC_NOTSUP);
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
        return crate::native_hooks::raw(Term::atom(if sent { atoms::TRUE } else { atoms::FALSE }));
    }
    if to.is_port() {
        // erl_bif_trace.c:665: erts_id2port_sflgs(.., ERTS_PORT_SFLGS_INVALID_LOOKUP).
        crate::port::erts_port().id2port_sflgs(to, crate::drv::SFLGS_INVALID_LOOKUP, |port| {
            crate::trace::delete_unalive_port_refs(port)
        });
        return crate::native_hooks::raw(Term::atom(atoms::FALSE));
    }
    crate::natives::bif::bif_error(c_p, arinsal_term::exc::EXC_BADARG)
}

#[inline(always)]
fn trace_bif_ret(c_p: *mut ProcessHeader, result: Result<Term, u64>) -> u64 {
    match result {
        Ok(value) => value.word(),
        Err(freason) => bif_error(c_p, freason),
    }
}

fn badarg() -> u64 {
    arinsal_term::exc::EXC_BADARG
}

fn make_list(process: &mut Process, values: impl IntoIterator<Item = Term>) -> Result<Term, u64> {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .list_from_iter(values)
        .map_err(|_| arinsal_term::exc::EXC_SYSTEM_LIMIT)
}

fn make_tuple(process: &mut Process, values: &[Term]) -> Result<Term, u64> {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .tuple(values)
        .map_err(|_| arinsal_term::exc::EXC_SYSTEM_LIMIT)
}

/// `erts_internal:trace_session_create/3`.
// Port of erts/emulator/beam/erl_bif_trace.c:1232 (erts_internal_trace_session_create_3),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_session_create_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [name, tracer, options] = bif_args::<3>(reg);
    trace_bif_ret(c_p, trace_session_create(process, name, tracer, options))
}

/// `erts_internal:trace_session_destroy/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:1278 (erts_internal_trace_session_destroy_1),
// OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_session_destroy_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args = bif_args::<1>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_SESSION_DESTROY_1),
            &args,
        );
    }
    let Some(session) = crate::trace::term_to_session(args[0], true) else {
        release_code_mod_permission();
        return bif_badarg_with_cause(c_p, crate::atom_cache::put("badopt"));
    };
    if !crate::trace::begin_destroy_session(session.get()) {
        release_code_mod_permission();
        return crate::native_hooks::raw(Term::atom(atoms::FALSE));
    }
    let finish = prepare_clear_all_trace_pattern(session);
    start_smp_bp_finisher(process, finish);
    erts_bif_yield_return(process, Term::atom(atoms::TRUE))
}

/// `erlang:trace_info/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:1386 (trace_info_2), OTP-29.1.1.
pub(crate) extern "C" fn trace_info_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args @ [spec, item] = bif_args::<2>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERLANG_TRACE_INFO_2),
            &args,
        );
    }
    let session = default_session();
    let mut continued = false;
    let result = trace_info(process, Some(&session), spec, item, &mut continued);
    if !continued {
        release_code_mod_permission();
    }
    trace_bif_ret(c_p, result)
}

/// `erts_internal:trace_info/3`.
// Port of erts/emulator/beam/erl_bif_trace.c:1407 (erts_internal_trace_info_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_info_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args @ [session, spec, item] = bif_args::<3>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_INFO_3),
            &args,
        );
    }
    let session = if atom_name(session).as_deref() == Some("any") {
        None
    } else {
        let Some(session) = live_session(session) else {
            release_code_mod_permission();
            return bif_badarg_with_cause(c_p, crate::atom_cache::put("session"));
        };
        Some(session)
    };
    let mut continued = false;
    let result = trace_info(process, session.as_ref(), spec, item, &mut continued);
    if !continued {
        release_code_mod_permission();
    }
    trace_bif_ret(c_p, result)
}

/// `erts_internal:trace/3` seizes code-modification permission or traps to this export.
// Port of erts/emulator/beam/erl_bif_trace.c:889-896 (erts_internal_trace_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args @ [spec, how, flags] = bif_args::<3>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_3),
            &args,
        );
    }
    let session = default_session();
    let result = trace(process, &session, spec, how, flags);
    release_code_mod_permission();
    trace_bif_ret(c_p, result)
}

/// `erts_internal:trace/4` resolves its session after acquiring code-modification permission.
// Port of erts/emulator/beam/erl_bif_trace.c:899-918 (erts_internal_trace_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_4(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args @ [session, spec, how, flags] = bif_args::<4>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_4),
            &args,
        );
    }
    let Some(session) = live_session(session) else {
        release_code_mod_permission();
        return bif_badarg_with_cause(c_p, crate::atom_cache::put("session"));
    };
    let result = trace(process, &session, spec, how, flags);
    release_code_mod_permission();
    trace_bif_ret(c_p, result)
}

/// `erts_internal:trace_pattern/3` seizes code-modification permission or traps to this export.
// Port of erts/emulator/beam/erl_bif_trace.c:303-311 (erts_internal_trace_pattern_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_pattern_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args @ [spec, pattern, flags] = bif_args::<3>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_PATTERN_3),
            &args,
        );
    }
    let session = default_session();
    let result = trace_pattern(process, session, spec, pattern, flags);
    trace_bif_ret(c_p, result)
}

/// `erts_internal:trace_pattern/4` releases permission on an invalid session.
// Port of erts/emulator/beam/erl_bif_trace.c:315-331 (erts_internal_trace_pattern_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_trace_pattern_4(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args @ [session, spec, pattern, flags] = bif_args::<4>(reg);
    if !try_seize_code_mod_permission(process) {
        return erts_bif_prep_yield(
            process,
            bif_table::trap_export(bif_table::BIF_ERTS_INTERNAL_TRACE_PATTERN_4),
            &args,
        );
    }
    let Some(session) = live_session(session) else {
        release_code_mod_permission();
        return bif_badarg_with_cause(c_p, crate::atom_cache::put("session"));
    };
    let result = trace_pattern(process, session, spec, pattern, flags);
    trace_bif_ret(c_p, result)
}

// Port of erts/emulator/beam/bif.h (ERTS_BIF_PREP_YIELD1..4), OTP-29.1.1.
fn erts_bif_prep_yield(
    process: &mut Process,
    export: &'static arinsal_term::ExportEntry,
    args: &[Term],
) -> u64 {
    crate::bif_traps::vbump_all_reds(process);
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
    erts_bif_prep_trap(process, reg, export, args);
    arinsal_term::THE_NON_VALUE
}

// Port of erts/emulator/beam/bif.h (ERTS_BIF_YIELD_RETURN), OTP-29.1.1.
fn erts_bif_yield_return(process: &mut Process, value: Term) -> u64 {
    erts_bif_prep_yield(
        process,
        crate::natives::sys::bif_return_trap_export(),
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
fn start_smp_bp_finisher(process: &Process, mut finish: FinishBp) {
    let stager = process
        .signal_probe()
        .expect("breakpoint stager is a process");
    finish.stager = Some(stager.erts_proc_inc_refc());
    schedule_smp_bp_finisher(process.runtime, finish);
    stager.erts_suspend_self();
}

/// Schedule the first breakpoint barrier for a BIF or the session destructor.
// Port of erts/emulator/beam/erl_bif_trace.c:507-516,1324-1348, OTP-29.1.1.
pub(crate) fn schedule_smp_bp_finisher(runtime: &Runtime, finish: FinishBp) {
    FINISH_BP.with_pending(|pending| {
        assert!(pending.is_none());
        *pending = Some(finish);
    });
    erts_schedule_code_barrier(
        &FINISH_BP.barrier,
        smp_bp_finisher,
        std::ptr::from_ref(runtime).cast_mut().cast(),
    );
}

// Port of erts/emulator/beam/erl_bif_trace.c:535 (smp_bp_finisher), OTP-29.1.1.
fn smp_bp_finisher(data: *mut ()) {
    let runtime = crate::code_ix::later_data::<Runtime>(data);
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
        crate::trace::finish_destroy_session(runtime, &finish.session);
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
    let scheduler_id = arinsal_erts_process::current_normal_scheduler().map_or(1, |id| id + 1);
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
    let runtime = session.runtime();
    if !crate::code_ix::try_seize_code_mod_permission_aux(trace_session_destroy_aux, address) {
        return;
    }
    assert!(crate::trace::begin_destroy_session(&session));
    let finish = prepare_clear_all_trace_pattern(session.claim());
    schedule_smp_bp_finisher(runtime, finish);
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
    trace_bp::stage_clear_session(finish.session.key(), &finish.exports, &finish.functions);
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
    process: &mut Process,
    session: SessionRef,
    mfa: ErtsCodeMfa,
    code_info: usize,
    key: Term,
    want: u32,
) {
    let bin = MagicBin::with_erts_payload_size_and_refn(
        TraceInfoTrap {
            is_active: AtomicBool::new(true),
        },
        std::mem::size_of::<TraceInfoTrap>(),
        crate::unique::ordinary_ref_words(process.next_ref()),
    );
    let arg = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
        .magic_ref(bin.clone());
    let stager = process
        .signal_probe()
        .expect("trace info runs in a process");
    let p = stager.erts_proc_inc_refc();
    stager.erts_suspend_self();
    erts_bif_prep_yield(
        process,
        TRACE_INFO_FINISH_EXPORT
            .get()
            .expect("erts_init_trace initialized the trap"),
        &[arg],
    );
    TRACE_INFO_STATE.with_pending(|pending| {
        assert!(pending.is_none());
        *pending = Some(TraceInfoState {
            phase: 0,
            p: Some(p),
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
                    trace_bp::collect_timem_info(state.session.key(), state.code_info);
                trace_bp::erts_commit_staged_bp();
            }
            2 => {
                (state.time, state.memory) = trace_bp::consolidate_timem_info(
                    state.session.key(),
                    state.code_info,
                    state.time.take(),
                    state.memory.take(),
                );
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
extern "C" fn bif_trace_info_finish_trap(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [arg] = bif_args::<1>(reg);
    let state = TRACE_INFO_STATE
        .with_pending(Option::take)
        .expect("trace info finished");
    debug_assert_eq!(state.phase, 3);
    let mut info = trace_bp::function_info(
        state.session.key(),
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
    let result = trace_info_func_epilogue(process, state.key, info);
    arg.with_magic_payload::<TraceInfoTrap, _>(|trap| {
        trap.is_active.store(false, Ordering::Relaxed);
    })
    .expect("the private trap has its magic reference");
    release_code_mod_permission();
    trace_bif_ret(c_p, result)
}

/// `erlang:seq_trace/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:3025 (seq_trace_2), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [component, value] = bif_args::<2>(reg);
    let Some(pid) = process.self_pid() else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    if component == Term::atom(atoms::SEQUENTIAL_TRACE_TOKEN) {
        crate::seq_trace::set_token_value(process, pid, value).word()
    } else {
        crate::seq_trace::set_component(process, pid, component, value).word()
    }
}

/// `erlang:seq_trace_info/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3216 (seq_trace_info_1), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_info_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [component] = bif_args::<1>(reg);
    let Some(pid) = process.self_pid() else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    crate::seq_trace::info(process, pid, component).word()
}

/// `erlang:seq_trace_print/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3229 (seq_trace_print_1), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_print_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [message] = bif_args::<1>(reg);
    crate::seq_trace::print(process, None, message).word()
}

/// `erlang:seq_trace_print/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:3248 (seq_trace_print_2), OTP-29.1.1.
pub(crate) extern "C" fn seq_trace_print_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [label, message] = bif_args::<2>(reg);
    crate::seq_trace::print(process, Some(label), message).word()
}

/// `erts_internal:system_monitor/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3384 (erts_internal_system_monitor_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_system_monitor_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [session] = bif_args::<1>(reg);
    let session = match system_monitor::resolve(session) {
        Ok(session) => session,
        Err(freason) => return bif_error(c_p, freason),
    };
    system_monitor::get(process, session.get()).word()
}

/// `erts_internal:system_monitor/3`.
// Port of erts/emulator/beam/erl_bif_trace.c:3405 (erts_internal_system_monitor_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_system_monitor_3(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [session, receiver, list] = bif_args::<3>(reg);
    let session = match system_monitor::resolve(session) {
        Ok(session) => session,
        Err(freason) => return bif_error(c_p, freason),
    };
    let proc_fields = crate::proc_create::raw::bif_process_fields(c_p);
    let result = crate::erts_proc_sched_data(process, |process, esdp| {
        system_monitor::set(process, proc_fields, esdp, session.get(), receiver, list)
    })
    .expect("system_monitor runs on a scheduler");
    trace_bif_ret(c_p, result)
}

/// `erlang:system_profile/0`.
// Port of erts/emulator/beam/erl_bif_trace.c:3757 (system_profile_0), OTP-29.1.1.
pub(crate) extern "C" fn system_profile_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    crate::natives::misc::profile_get(process).word()
}

/// `erlang:system_profile/2`.
// Port of erts/emulator/beam/erl_bif_trace.c:3762 (system_profile_2), OTP-29.1.1.
pub(crate) extern "C" fn system_profile_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let args = bif_args::<2>(reg);
    crate::natives::misc::profile_set(process, &args).word()
}

/// `erlang:trace_delivered/1`.
// Port of erts/emulator/beam/erl_bif_trace.c:3900 (trace_delivered_1), OTP-29.1.1.
pub(crate) extern "C" fn trace_delivered_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [target] = bif_args::<1>(reg);
    crate::erts_proc_sched_data(process, |process, esdp| {
        crate::signals::trace_delivered(process, esdp, target)
    })
    .expect("trace_delivered runs on a scheduler")
    .word()
}

fn atom_name(term: Term) -> Option<String> {
    Some(global_atoms().text(term.as_atom()?)?.to_string())
}
fn default_session() -> SessionRef {
    crate::trace::raw::reference(erts_trace_session_0())
}

fn live_session(session: Term) -> Option<SessionRef> {
    crate::trace::term_to_session(session, false)
}

// Port of erts/emulator/beam/erl_process.h:1740 (F_TRACE_FLAG), OTP-29.1.1.
// Timestamp type occupies the low 3 bits (`ERTS_TRACE_TS_TYPE_BITS`).
pub(crate) fn trace_flag_bit(name: &str) -> Option<u64> {
    let bit = |n: u32| 1u64 << (3 + n);
    Some(match name {
        "send" => crate::trace::SEND,
        "receive" => crate::trace::RECEIVE,
        "set_on_spawn" => crate::trace::SET_ON_SPAWN,
        "set_on_first_spawn" => crate::trace::SET_ON_FIRST_SPAWN,
        "set_on_link" => crate::trace::SET_ON_LINK,
        "set_on_first_link" => bit(6),
        "call" => crate::trace::CALL,
        "procs" => crate::trace::PROCS,
        "running" => crate::trace::RUNNING,
        "garbage_collection" => crate::trace::GC,
        "arity" => crate::trace::ARITY,
        "return_to" => crate::trace::RETURN_TO,
        "silent" => crate::trace::SILENT,
        "scheduler_id" => crate::trace::SCHEDULER_ID,
        "running_ports" => crate::trace::RUNNING_PORTS,
        "running_procs" => crate::trace::RUNNING_PROCS,
        "ports" => crate::trace::PORTS,
        "exiting" => bit(21),
        "timestamp" => crate::trace::TIMESTAMP,
        "strict_monotonic_timestamp" => crate::trace::STRICT_MONOTONIC_TIMESTAMP,
        "monotonic_timestamp" => crate::trace::MONOTONIC_TIMESTAMP,
        "all" => {
            crate::trace::SEND
                | crate::trace::RECEIVE
                | crate::trace::SET_ON_SPAWN
                | crate::trace::SET_ON_FIRST_SPAWN
                | crate::trace::SET_ON_LINK
                | bit(6)
                | crate::trace::CALL
                | crate::trace::PROCS
                | crate::trace::RUNNING
                | crate::trace::GC
                | crate::trace::RETURN_TO
                | crate::trace::ARITY
                | crate::trace::SILENT
                | bit(18)
                | crate::trace::SCHEDULER_ID
                | bit(21)
                | crate::trace::RUNNING_PORTS
                | crate::trace::PORTS
                | crate::trace::TIMESTAMP
                | crate::trace::MONOTONIC_TIMESTAMP
                | crate::trace::STRICT_MONOTONIC_TIMESTAMP
        }
        _ => return None,
    })
}

// Port of erts/emulator/beam/erl_bif_trace.c:890 (erts_internal_trace_3), OTP-29.1.1.
fn trace(
    process: &Process,
    trace_session: &SessionRef,
    spec: Term,
    how: Term,
    flags: Term,
) -> Result<Term, u64> {
    let session = trace_session.key();
    let caller = process.self_pid().expect("trace runs in a process");
    let on = if how == Term::atom(arinsal_term::atoms::TRUE) {
        true
    } else if how == Term::atom(arinsal_term::atoms::FALSE) {
        false
    } else {
        return Err(badarg());
    };
    let mut mask = 0u64;
    let mut tracer = if session == 0 {
        crate::trace::Tracer::Pid(caller)
    } else {
        match crate::trace::session_tracer(session).ok_or_else(badarg)? {
            crate::trace::Tracer::Default => crate::trace::Tracer::Pid(caller),
            tracer => tracer,
        }
    };
    for flag in list(flags).ok_or_else(badarg)? {
        if let Some(name) = atom_name(flag) {
            mask |= trace_flag_bit(&name).ok_or_else(badarg)?;
            continue;
        }
        let (arity, [tag, target, state]) =
            crate::natives::raw::tuple_prefix::<3>(flag).ok_or_else(badarg)?;
        let name = atom_name(tag).ok_or_else(badarg)?;
        if name != "tracer" || !matches!(arity, 2 | 3) {
            return Err(badarg());
        }
        // Port of erts/emulator/beam/erl_bif_trace.c:1010-1030 (parse_trace_flags): a session's
        // tracer is fixed at creation, so `{tracer, _}` is only valid for the legacy session.
        if session != 0
            && !matches!(
                crate::trace::session_tracer(session),
                Some(crate::trace::Tracer::Default)
            )
        {
            return Err(badarg());
        }
        if arity == 3 {
            tracer = module_tracer(target, state)?;
            continue;
        }
        if let Some((module, state)) = tuple2(target) {
            tracer = module_tracer(module, state)?;
            continue;
        }
        if let Some(pid) = Pid::from_term(target) {
            tracer = crate::trace::Tracer::Pid(pid);
        } else if target.is_port() {
            tracer = crate::trace::Tracer::Port(target);
        } else {
            return Err(badarg());
        }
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
    let runtime = process.runtime;
    let matched = if let Some(pid) = Pid::from_term(spec) {
        crate::trace::start_trace(process, trace_session, pid, on, process_mask, &tracer)
    } else if spec.is_port() {
        // erl_bif_trace.c:978: erts_id2port_sflgs(.., ERTS_PORT_SFLGS_INVALID_TRACER_LOOKUP).
        crate::port::erts_port()
            .id2port_sflgs(spec, crate::drv::SFLGS_INVALID_LOOKUP, |port| {
                crate::trace::start_port_trace(runtime, trace_session, port, on, port_mask, &tracer)
            })
            .flatten()
    } else {
        let selector = atom_name(spec).ok_or_else(badarg)?;
        let selector = selector.as_str();
        let existing = matches!(
            selector,
            "all" | "existing" | "processes" | "existing_processes" | "ports" | "existing_ports"
        );
        let new = matches!(
            selector,
            "all" | "new" | "processes" | "new_processes" | "ports" | "new_ports"
        );
        if !existing && !new {
            return Err(badarg());
        }
        let only_procs = matches!(
            selector,
            "processes" | "new_processes" | "existing_processes"
        );
        let only_ports = matches!(selector, "ports" | "new_ports" | "existing_ports");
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
                        crate::trace::start_port_trace(
                            runtime,
                            trace_session,
                            port,
                            on,
                            port_mask,
                            &tracer,
                        )
                    }) == Some(true)
                    {
                        matches += 1;
                    }
                });
            }
            if new && !only_ports && process_mask != 0 {
                crate::trace::configure_new_processes(
                    trace_session,
                    on,
                    process_mask,
                    tracer.clone(),
                );
            }
            if new && !only_procs && port_mask != 0 {
                crate::trace::configure_new_ports(trace_session, on, port_mask, tracer.clone());
            }
            matches
        };
        let matches = if existing {
            crate::erts_proc_sched_data_ref(process, |esdp| {
                crate::erts_trace_existing(
                    esdp,
                    procs,
                    |tracee, locks, refs| {
                        crate::trace::start_tracee(
                            runtime,
                            trace_session,
                            tracee.pid().into(),
                            refs,
                            on,
                            process_mask,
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
        return Ok(Term::small(matches as i64).expect("matched tracee count"));
    };
    if matched.ok_or_else(badarg)? {
        return Ok(Term::small(1).expect("one matched tracee"));
    }
    // Port of erts/emulator/beam/erl_bif_trace.c:1172 (already_traced), OTP-29.1.1.
    crate::utils::send_error_to_logger_str(
        runtime,
        caller,
        process.heap.abi.group_leader,
        "** can only have one tracer per process\n",
    );
    Err(badarg())
}

// Port of erts/emulator/beam/erl_bif_trace.c:1232-1276 (trace_session_create), OTP-29.1.1.
pub(crate) fn trace_session_create(
    process: &mut Process,
    name: Term,
    tracer_term: Term,
    options: Term,
) -> Result<Term, u64> {
    let name_atom = name.as_atom().ok_or_else(badarg)?;
    if options != Term::NIL {
        return Err(badarg());
    }
    let tracer = if tracer_term == Term::atom(arinsal_term::atoms::UNDEFINED) {
        crate::trace::Tracer::Default
    } else if let Some(pid) = Pid::from_term(tracer_term) {
        crate::trace::Tracer::Pid(pid)
    } else if tracer_term.is_port() {
        crate::trace::Tracer::Port(tracer_term)
    } else if let Some((module, state)) = tuple2(tracer_term) {
        module_tracer(module, state)?
    } else {
        return Err(badarg());
    };
    let (session, weak_id) = crate::trace::create_session(process, name_atom, tracer);
    let handle = crate::trace::session_handle(process, session);
    let reference =
        TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)).magic_ref(handle);
    let weak_id = Term::small(weak_id).ok_or_else(badarg)?;
    let weak_ref = make_tuple(process, &[name, weak_id])?;
    make_tuple(process, &[reference, weak_ref])
}

// Port of erts/emulator/beam/erl_trace.c:3017-3060 (load_tracer_nif), OTP-29.1.1.
fn module_tracer(module: Term, state: Term) -> Result<crate::trace::Tracer, u64> {
    let module = atom_name(module).ok_or_else(badarg)?;
    if !crate::natives::nif::has_tracer_nifs(&module) {
        return Err(badarg());
    }
    let state = arinsal_term::to_owned(state).map_err(|_| badarg())?;
    Ok(crate::trace::Tracer::Module { module, state })
}

fn trace_flag_names() -> &'static [(&'static str, u64)] {
    &[
        ("running_procs", crate::trace::RUNNING_PROCS),
        ("running_ports", crate::trace::RUNNING_PORTS),
        ("ports", crate::trace::PORTS),
        ("scheduler_id", crate::trace::SCHEDULER_ID),
        ("silent", crate::trace::SILENT),
        ("return_to", crate::trace::RETURN_TO),
        ("arity", crate::trace::ARITY),
        ("garbage_collection", crate::trace::GARBAGE_COLLECTION),
        ("exiting", crate::trace::EXITING),
        ("running", crate::trace::RUNNING),
        ("set_on_first_link", crate::trace::FIRST_LINK),
        ("set_on_link", crate::trace::SET_ON_LINK),
        ("set_on_first_spawn", crate::trace::SET_ON_FIRST_SPAWN),
        ("procs", crate::trace::PROCS),
        ("call", crate::trace::CALL),
        ("set_on_spawn", crate::trace::SET_ON_SPAWN),
        ("receive", crate::trace::RECEIVE),
        ("send", crate::trace::SEND),
        ("monotonic_timestamp", crate::trace::MONOTONIC_TIMESTAMP),
        (
            "strict_monotonic_timestamp",
            crate::trace::STRICT_MONOTONIC_TIMESTAMP,
        ),
        ("timestamp", crate::trace::TIMESTAMP),
    ]
}

fn process_trace_flag_names() -> impl Iterator<Item = (&'static str, u64)> + Clone {
    trace_flag_names()
        .iter()
        .copied()
        .filter(|(_, bit)| *bit & (crate::trace::PORTS | crate::trace::RUNNING_PORTS) == 0)
}

fn port_trace_flag_names() -> impl Iterator<Item = (&'static str, u64)> {
    const PORT_FLAGS: u64 = crate::trace::SEND
        | crate::trace::RECEIVE
        | crate::trace::TIMESTAMP
        | crate::trace::STRICT_MONOTONIC_TIMESTAMP
        | crate::trace::MONOTONIC_TIMESTAMP
        | crate::trace::SILENT
        | crate::trace::RUNNING_PORTS
        | crate::trace::PORTS
        | crate::trace::SCHEDULER_ID;
    trace_flag_names()
        .iter()
        .copied()
        .filter(|(_, bit)| *bit & PORT_FLAGS != 0)
}

fn trace_tracer_term(process: &mut Process, tracer: crate::trace::Tracer) -> Result<Term, u64> {
    Ok(match tracer {
        crate::trace::Tracer::Default => Term::NIL,
        crate::trace::Tracer::Pid(pid) => pid.to_term().unwrap_or(Term::NIL),
        crate::trace::Tracer::Port(id) => id,
        crate::trace::Tracer::Module { module, state, .. } => {
            let module = Term::atom(global_atoms().intern(&module).map_err(|_| badarg())?);
            let state = arinsal_term::from_owned(
                &state,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| badarg())?;
            make_tuple(process, &[module, state])?
        }
    })
}

fn trace_session_refs_term(process: &mut Process, refs: Vec<(String, i64)>) -> Result<Term, u64> {
    let refs = refs
        .into_iter()
        .map(|(name, weak_id)| {
            let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
            let weak_id = if weak_id < 0 {
                Term::atom(arinsal_term::atoms::DEFAULT)
            } else {
                Term::small(weak_id).ok_or_else(badarg)?
            };
            make_tuple(process, &[name, weak_id])
        })
        .collect::<Result<Vec<_>, _>>()?;
    make_list(process, refs)
}

// Port of erts/emulator/beam/erl_bif_trace.c:1403-1465, OTP-29.1.1.
fn trace_info(
    process: &mut Process,
    trace_session: Option<&SessionRef>,
    spec: Term,
    item: Term,
    continued: &mut bool,
) -> Result<Term, u64> {
    let session = trace_session.map_or(0, SessionRef::key);
    if let Some(trace_session) = trace_session
        && atom_name(spec).as_deref() == Some("system")
    {
        if atom_name(item).as_deref() != Some("all") {
            return Err(badarg());
        }
        return Ok(system_monitor::make_result(
            process,
            trace_session.get(),
            spec,
        ));
    }
    if atom_name(spec).as_deref() == Some("on_load") {
        if trace_session.is_none() && atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace_bp::on_load_patterns_of()
                .into_iter()
                .filter_map(|(session, _)| crate::trace::session_ref(session))
                .collect();
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        return trace_info_on_load(process, session, item);
    }
    if let Some(event) = atom_name(spec)
        && matches!(event.as_str(), "send" | "receive")
    {
        if trace_session.is_none() && atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::session_refs();
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        if atom_name(item).as_deref() != Some("match_spec") {
            return Err(badarg());
        }
        let (enabled, match_spec) = crate::trace::event_match_spec(session, &event);
        let value = if !enabled {
            Term::atom(arinsal_term::atoms::FALSE)
        } else if let Some(match_spec) = match_spec {
            arinsal_term::from_owned(
                &match_spec,
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            )
            .map_err(|_| badarg())?
        } else {
            Term::atom(arinsal_term::atoms::TRUE)
        };
        return make_tuple(process, &[item, value]);
    }
    if trace_session.is_none()
        && atom_name(spec).as_deref() == Some("any")
        && atom_name(item).as_deref() == Some("session")
    {
        // Port of erts/emulator/beam/erl_bif_trace.c:2427-2468
        // (trace_info_sessions), OTP-29.1.1.
        let refs = crate::trace::session_refs()
            .into_iter()
            .map(|(name, weak_id)| {
                let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
                let weak_id = if weak_id < 0 {
                    Term::atom(arinsal_term::atoms::DEFAULT)
                } else {
                    Term::small(weak_id).ok_or_else(badarg)?
                };
                make_tuple(process, &[name, weak_id])
            })
            .collect::<Result<Vec<_>, _>>()?;
        let refs = make_list(process, refs)?;
        return make_tuple(process, &[item, refs]);
    }
    if matches!(atom_name(spec).as_deref(), Some("new" | "new_processes")) {
        if trace_session.is_none() && atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::new_process_session_refs();
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::new_process_flags(process, session);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                process_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::new_process_tracer(process, session)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if atom_name(spec).as_deref() == Some("new_ports") {
        if trace_session.is_none() && atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::new_port_session_refs();
            let refs = trace_session_refs_term(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::new_port_flags(process, session);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                port_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::new_port_tracer(process, session)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if spec.classify() == TermKind::Tuple {
        let mfa = get_mfa_tuple(spec).ok_or_else(badarg)?;
        return trace_info_function(process, trace_session, mfa, item, continued);
    }
    if spec.is_port() {
        if !crate::port::is_live(spec) {
            return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
        }
        if trace_session.is_none() && atom_name(item).as_deref() == Some("session") {
            let refs = crate::trace::port_session_refs(spec)
                .into_iter()
                .map(|(name, weak_id)| {
                    let name = Term::atom(global_atoms().intern(&name).expect("session name atom"));
                    let weak_id = if weak_id < 0 {
                        Term::atom(arinsal_term::atoms::DEFAULT)
                    } else {
                        Term::small(weak_id).ok_or_else(badarg)?
                    };
                    make_tuple(process, &[name, weak_id])
                })
                .collect::<Result<Vec<_>, _>>()?;
            let refs = make_list(process, refs)?;
            return make_tuple(process, &[item, refs]);
        }
        let flags = crate::trace::port_flags(process, session, spec);
        let value = match atom_name(item).as_deref() {
            Some("flags") => make_list(
                process,
                port_trace_flag_names()
                    .filter(|(_, bit)| flags & bit != 0)
                    .map(|(name, _)| crate::atom_cache::put(name)),
            )?,
            Some("tracer") => crate::trace::port_tracer(process, session, spec)
                .map(|tracer| trace_tracer_term(process, tracer))
                .transpose()?
                .unwrap_or(Term::NIL),
            _ => return Ok(Term::atom(arinsal_term::atoms::UNDEFINED)),
        };
        return make_tuple(process, &[item, value]);
    }
    if let Some(pid) = Pid::from_term(spec) {
        return trace_info_pid(process, trace_session, pid, item);
    }
    if spec.is_pid() {
        return Ok(Term::atom(atoms::UNDEFINED));
    }
    Err(badarg())
}

/// The argument owned by a queued trace-info RPC.
// Port of erts/emulator/beam/erl_bif_trace.c:1580 (ErtsTraceInfoProcReq), OTP-29.1.1.
pub(crate) struct ErtsTraceInfoProcReq {
    key: Term,
    session: Option<SessionRef>,
}

// Port of erts/emulator/beam/erl_bif_trace.c:1712-1737 (trace_info_pid), OTP-29.1.1.
fn trace_info_pid(
    process: &mut Process,
    session: Option<&SessionRef>,
    pid: Pid,
    key: Term,
) -> Result<Term, u64> {
    match (session, atom_name(key).as_deref()) {
        (Some(_), Some("flags" | "tracer")) | (None, Some("session")) => {}
        _ => return Err(badarg()),
    }
    let request = ErtsTraceInfoProcReq {
        key,
        session: session.cloned(),
    };
    let reference = crate::process::erts_proc_sig_send_rpc_request(
        process,
        pid,
        true,
        trace_info_tracee,
        Some(crate::process::RpcArg::TraceInfo(request)),
    );
    let Some(reference) = reference else {
        return Ok(Term::atom(atoms::UNDEFINED));
    };
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
    erts_bif_prep_trap(
        process,
        reg,
        crate::natives::sys::await_result_export(),
        &[reference],
    );
    Ok(Term::NON_VALUE)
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
    let tracee = crate::proc_create::raw::bif_process_fields(c_p.cast());
    if tracee.proc_state().load(Ordering::Acquire) & crate::psflg::EXITING != 0 {
        return Term::atom(atoms::UNDEFINED);
    }
    let c_p = crate::proc_create::raw::process_from_header(c_p.cast());
    let (mut fragment, value) = if let Some(session) = session {
        let (flags, tracer) = crate::trace::trace_info_tracee(c_p, session.key());
        if key == Term::atom(atoms::FLAGS) {
            let names = process_trace_flag_names()
                .filter(|(_, bit)| flags & bit != 0)
                .map(|(name, _)| crate::atom_cache::put(name));
            let mut fragment = MessageHeapBlock::with_words(3 + 2 * names.clone().count());
            let value = TermBuilder::new(&mut fragment)
                .list_from_iter(names)
                .expect("sized trace flags fragment");
            (fragment, value)
        } else {
            // Module tracer state is stored as OwnedTerm. Materialize it for size_object.
            let mut scratch = arinsal_term::VecHeap::new();
            let tracer = match tracer {
                crate::trace::Tracer::Default => Term::NIL,
                crate::trace::Tracer::Pid(pid) => pid.into(),
                crate::trace::Tracer::Port(port) => port,
                crate::trace::Tracer::Module { module, state } => {
                    let state = arinsal_term::from_owned(&state, &mut scratch)
                        .expect("stored tracer state is a term");
                    TermBuilder::new(&mut scratch).tuple2(crate::atom_cache::put(&module), state)
                }
            };
            let words = arinsal_term::size_object(tracer);
            let mut fragment = MessageHeapBlock::with_words(3 + words);
            let value = TermBuilder::new(&mut fragment)
                .copy_struct(tracer, words)
                .expect("sized tracer fragment");
            (fragment, value)
        }
    } else {
        let refs = crate::trace::process_session_refs(c_p);
        let mut fragment = MessageHeapBlock::with_words(3 + 5 * refs.len());
        let mut list = Term::NIL;
        let mut builder = TermBuilder::new(&mut fragment);
        for (name, id) in refs.into_iter().rev() {
            let id = Term::small(id)
                .filter(|_| id >= 0)
                .unwrap_or(Term::atom(atoms::DEFAULT));
            let weak_ref = builder.tuple2(crate::atom_cache::put(&name), id);
            list = builder.cons(weak_ref, list);
        }
        (fragment, list)
    };
    let result = TermBuilder::new(&mut fragment).tuple2(key, value);
    *heap.expect("trace-info RPC returns a fragment") = Some(fragment);
    result
}

/// The tracer of a `{meta, Tracer}` or `{meta, Module, State}` trace_pattern flag.
// Port of erts/emulator/beam/erl_trace.c:3090-3129 (erts_term_to_tracer), OTP-29.1.1.
fn meta_tracer_from_term(flag: Term) -> Result<crate::trace::Tracer, u64> {
    let (arity, [prefix, tracer, state]) =
        crate::natives::raw::tuple_prefix::<3>(flag).ok_or_else(badarg)?;
    let from_state = |term: Term| {
        if let Some(pid) = Pid::from_term(term) {
            Ok(crate::trace::Tracer::Pid(pid))
        } else if term.is_port() {
            Ok(crate::trace::Tracer::Port(term))
        } else {
            Err(badarg())
        }
    };
    if atom_name(prefix).as_deref() != Some("meta") {
        return Err(badarg());
    }
    match arity {
        2 => from_state(tracer),
        3 => module_tracer(tracer, state),
        _ => Err(badarg()),
    }
}

/// `trace_info({M,F,A}, Key)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c:1913-1960 (trace_info_func) and 2132-2290
// (trace_info_func_epilogue), OTP-29.1.1.
fn trace_info_function(
    process: &mut Process,
    session: Option<&SessionRef>,
    mfa: ErtsCodeMfa,
    item: Term,
    continued: &mut bool,
) -> Result<Term, u64> {
    use trace_bp::{WANT_COUNT, WANT_MEMORY, WANT_META, WANT_TIME, WANT_TRACE};
    let key = atom_name(item).unwrap_or_default();
    let local = trace_bp::erts_find_local_func(&mfa);
    let export = export_info(&mfa);
    let Some(session) = session else {
        if key != "session" {
            return Err(badarg());
        }
        // Port of erts/emulator/beam/erl_bif_trace.c:2427-2468 (trace_info_sessions), OTP-29.1.1.
        let Some(local) = local else {
            return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::UNDEFINED)]);
        };
        let refs = trace_bp::sessions_for_function(local, export)
            .into_iter()
            .filter_map(crate::trace::session_ref)
            .collect();
        let refs = trace_session_refs_term(process, refs)?;
        return make_tuple(process, &[item, refs]);
    };
    let want = match key.as_str() {
        "traced" | "match_spec" => WANT_TRACE,
        "meta" | "meta_match_spec" => WANT_META,
        "call_count" => WANT_COUNT,
        "call_time" => WANT_TIME,
        "call_memory" => WANT_MEMORY,
        "all" => WANT_TRACE | WANT_META | WANT_COUNT | WANT_TIME | WANT_MEMORY,
        _ => return Err(badarg()),
    };
    let info = trace_bp::function_info(session.key(), local, export, want);
    if local.is_none() && info.got == 0 {
        return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::UNDEFINED)]);
    }
    if info.counters_active {
        let local = local.expect("call time and memory are local breakpoints");
        trace_bp::prepare_timem_info(session.key(), local, want);
        trace_info_trap(process, session.clone(), mfa, local, item, want);
        *continued = true;
        return Ok(Term::NON_VALUE);
    }
    trace_info_func_epilogue(process, item, info)
}

// Port of erts/emulator/beam/erl_bif_trace.c:2132 (trace_info_func_epilogue), OTP-29.1.1.
fn trace_info_func_epilogue(
    process: &mut Process,
    item: Term,
    info: trace_bp::FunctionInfo,
) -> Result<Term, u64> {
    use trace_bp::{GOT_COUNT, GOT_GLOBAL, GOT_LOCAL, GOT_MEMORY, GOT_META, GOT_TIME};
    let key = atom_name(item).expect("trace_info_func validated the key");
    if info.got == 0 {
        return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::FALSE)]);
    }
    let owned = |process: &mut Process, term: &arinsal_etf::OwnedTerm| {
        arinsal_term::from_owned(
            term,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg())
    };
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
        match_spec = owned(process, spec)?;
    }
    let tracer_term = |process: &mut Process, tracer: crate::trace::Tracer| match tracer {
        crate::trace::Tracer::Default => Ok(Term::atom(arinsal_term::atoms::FALSE)),
        tracer => trace_tracer_term(process, tracer),
    };
    let meta_match_spec = |process: &mut Process| -> Result<Term, u64> {
        if info.got & GOT_META == 0 {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        }
        match &info.meta_ms {
            Some(spec) => owned(process, spec),
            None => Ok(Term::NIL),
        }
    };
    let call_count = |process: &mut Process| {
        if info.got & GOT_COUNT == 0 {
            return Term::atom(arinsal_term::atoms::FALSE);
        }
        arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap))
            .int_from_i64(info.count as i64)
    };
    // Port of erts/emulator/beam/beam_bp.c:1664-1736 (erts_build_timem_info).
    let call_time = |process: &mut Process| -> Result<Term, u64> {
        let Some(entries) = info.time.as_ref().filter(|_| info.got & GOT_TIME != 0) else {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        };
        let mut tuples = Vec::new();
        for (pid, count, nanos) in entries {
            let micros = nanos / 1000;
            let tuple = make_tuple(
                process,
                &[
                    pid.to_term().ok_or_else(badarg)?,
                    Term::small(*count).ok_or_else(badarg)?,
                    Term::small(micros / 1_000_000).ok_or_else(badarg)?,
                    Term::small(micros % 1_000_000).ok_or_else(badarg)?,
                ],
            )?;
            tuples.push(tuple);
        }
        make_list(process, tuples)
    };
    let call_memory = |process: &mut Process| -> Result<Term, u64> {
        let Some(entries) = info.memory.as_ref().filter(|_| info.got & GOT_MEMORY != 0) else {
            return Ok(Term::atom(arinsal_term::atoms::FALSE));
        };
        let mut tuples = Vec::new();
        for (pid, count, words) in entries {
            let words = arinsal_term::TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(
                &mut process.heap,
            ))
            .int_from_i64(*words);
            let tuple = make_tuple(
                process,
                &[
                    pid.to_term().ok_or_else(badarg)?,
                    Term::small(*count).ok_or_else(badarg)?,
                    words,
                ],
            )?;
            tuples.push(tuple);
        }
        make_list(process, tuples)
    };
    let value = match key.as_str() {
        "traced" => traced,
        "match_spec" => match_spec,
        "meta" => {
            // Backwards compatibility: no meta tracer is `[]`.
            match tracer_term(process, info.meta.clone())? {
                term if term == Term::atom(arinsal_term::atoms::FALSE) => Term::NIL,
                term => term,
            }
        }
        "meta_match_spec" => meta_match_spec(process)?,
        "call_count" => call_count(process),
        "call_time" => call_time(process)?,
        "call_memory" => call_memory(process)?,
        _ => {
            let meta = tracer_term(process, info.meta.clone())?;
            let meta_match_spec = meta_match_spec(process)?;
            let call_count = call_count(process);
            let call_time = call_time(process)?;
            let call_memory = call_memory(process)?;
            let entries = [
                ("traced", traced),
                ("match_spec", match_spec),
                ("meta", meta),
                ("meta_match_spec", meta_match_spec),
                ("call_memory", call_memory),
                ("call_time", call_time),
                ("call_count", call_count),
            ];
            let mut pairs = Vec::new();
            for (key, value) in entries {
                pairs.push(make_tuple(process, &[crate::atom_cache::put(key), value])?);
            }
            make_list(process, pairs)?
        }
    };
    make_tuple(process, &[item, value])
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

/// Validate a trace match specification like `db_match_set_compile`.
// Port of erts/emulator/beam/erl_db_util.c:1212-1232 (erts_match_set_compile freason), OTP-29.1.1.
/// `event` is `Some(receive)` for send and receive event patterns, `None` for call patterns.
fn compile_trace_pattern(
    pattern: Term,
    event: Option<bool>,
) -> Result<crate::db::match_spec::MatchProgram, u64> {
    let compiled = match event {
        Some(receive) => crate::db::match_spec::MatchProgram::compile_trace_event(pattern, receive),
        None => crate::db::match_spec::MatchProgram::compile_trace(pattern),
    };
    match compiled {
        Ok(program) => Ok(program),
        Err(crate::db::EtsError::Term(arinsal_term::TermError::SystemLimit)) => {
            Err(arinsal_term::exc::EXC_SYSTEM_LIMIT)
        }
        Err(_) => Err(badarg()),
    }
}

/// `trace_info(on_load, Key)` of a session.
// Port of erts/emulator/beam/erl_bif_trace.c:2292-2420 (trace_info_on_load), OTP-29.1.1.
fn trace_info_on_load(process: &mut Process, session: u64, item: Term) -> Result<Term, u64> {
    let Some(state) = crate::trace_bp::on_load_pattern(session) else {
        return make_tuple(process, &[item, Term::atom(arinsal_term::atoms::FALSE)]);
    };
    let flags = state.flags;
    let owned = |process: &mut Process, term: &Option<Arc<trace_bp::MatchSpec>>| match term {
        Some(term) => arinsal_term::from_owned(
            &term.source,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .map_err(|_| badarg()),
        None => Ok(Term::NIL),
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
    let value = match atom_name(item).as_deref() {
        Some("traced") => traced,
        Some("match_spec") => {
            if !flags.breakpoint || flags.local {
                owned(process, &state.match_spec)?
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some("meta") => {
            if flags.meta {
                match state.meta_tracer.clone() {
                    crate::trace::Tracer::Default => Term::atom(arinsal_term::atoms::FALSE),
                    tracer => trace_tracer_term(process, tracer)?,
                }
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some("meta_match_spec") => {
            if flags.meta {
                owned(process, &state.meta_match_spec)?
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            }
        }
        Some("call_count") => bool_atom(flags.call_count),
        Some("call_time") => bool_atom(flags.call_time),
        Some("call_memory") => bool_atom(flags.call_memory),
        Some("all") => {
            let mut match_spec = if flags.local || !flags.breakpoint {
                Term::NIL
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            if state.match_spec.is_some() {
                match_spec = owned(process, &state.match_spec)?;
            }
            let mut meta_match_spec = if flags.meta {
                Term::NIL
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            if state.meta_match_spec.is_some() {
                meta_match_spec = owned(process, &state.meta_match_spec)?;
            }
            let meta = if flags.meta {
                match state.meta_tracer.clone() {
                    crate::trace::Tracer::Default => Term::atom(arinsal_term::atoms::FALSE),
                    tracer => trace_tracer_term(process, tracer)?,
                }
            } else {
                Term::atom(arinsal_term::atoms::FALSE)
            };
            let entries = [
                ("traced", traced),
                ("match_spec", match_spec),
                ("meta", meta),
                ("meta_match_spec", meta_match_spec),
                ("call_count", bool_atom(flags.call_count)),
            ];
            let mut pairs = Vec::new();
            for (key, value) in entries {
                pairs.push(make_tuple(process, &[crate::atom_cache::put(key), value])?);
            }
            make_list(process, pairs)?
        }
        _ => return Err(badarg()),
    };
    make_tuple(process, &[item, value])
}

// Port of erts/emulator/beam/erl_bif_trace.c:335 (trace_pattern), OTP-29.1.1.
fn trace_pattern(
    process: &mut Process,
    session: SessionRef,
    spec: Term,
    pattern: Term,
    flags: Term,
) -> Result<Term, u64> {
    let result = stage_trace_pattern(process, &session, spec, pattern, flags);
    if let Ok((matches, Some(finish))) = result {
        start_smp_bp_finisher(process, finish);
        erts_bif_yield_return(process, matches);
        return Ok(Term::NON_VALUE);
    }
    release_code_mod_permission();
    result.map(|(matches, _)| matches)
}

// Port of erts/emulator/beam/erl_bif_trace.c:335-507 (trace_pattern staging), OTP-29.1.1.
fn stage_trace_pattern(
    process: &mut Process,
    trace_session: &SessionRef,
    spec: Term,
    pattern: Term,
    flags: Term,
) -> Result<(Term, Option<FinishBp>), u64> {
    let session = trace_session.key();
    // Patch the current code of every module, including loads this scheduler's VM has not seen.
    if let Some(event) = atom_name(spec)
        && matches!(event.as_str(), "send" | "receive")
    {
        // Port of erts/emulator/beam/erl_bif_trace.c:484-502 and 2800-2828,
        // OTP-29.1.1. Event patterns are session state, not MFA breakpoints.
        let owned_flags = arinsal_term::to_owned(flags).map_err(|_| badarg())?;
        let empty_flags = match &owned_flags {
            arinsal_etf::OwnedTerm::Nil => true,
            arinsal_etf::OwnedTerm::List { elems, tail } => {
                elems.is_empty() && **tail == arinsal_etf::OwnedTerm::Nil
            }
            _ => false,
        };
        if !empty_flags {
            return Err(badarg());
        }
        let (enabled, match_spec) = if pattern == Term::atom(arinsal_term::atoms::FALSE) {
            (false, None)
        } else {
            let mut match_spec = None;
            if pattern != Term::atom(arinsal_term::atoms::TRUE) && pattern != Term::NIL {
                let program = compile_trace_pattern(pattern, Some(event == "receive"))?;
                let owned = arinsal_term::to_owned(pattern).map_err(|_| badarg())?;
                match_spec = Some((owned, program));
            }
            (true, match_spec)
        };
        crate::trace::stage_event_pattern(trace_session, &event, enabled, match_spec);
        let finish = FinishBp::new(trace_session.clone(), enabled, false, false);
        return Ok((Term::small(1).expect("one matched event"), Some(finish)));
    }
    let flag_values = list(flags).ok_or_else(badarg)?;
    // Port of erts/emulator/beam/erl_bif_trace.c:344-420 (trace_pattern flag list), OTP-29.1.1.
    let session_tracer_nil = matches!(
        crate::trace::session_tracer(session),
        None | Some(crate::trace::Tracer::Default)
    );
    let mut names: Vec<String> = Vec::new();
    let mut meta_tracer: Option<crate::trace::Tracer> = None;
    let mut is_global = false;
    for flag in flag_values {
        if flag.classify() == TermKind::Tuple && session_tracer_nil {
            meta_tracer = Some(meta_tracer_from_term(flag)?);
            names.push("meta".into());
            continue;
        }
        let name = atom_name(flag).ok_or_else(badarg)?;
        match name.as_str() {
            "local" | "call_count" | "call_time" | "call_memory" if !is_global => {}
            "meta" if !is_global => {
                if meta_tracer.is_none() {
                    meta_tracer = Some(match crate::trace::session_tracer(session) {
                        None | Some(crate::trace::Tracer::Default) => {
                            crate::trace::Tracer::Pid(process.self_pid().ok_or_else(badarg)?)
                        }
                        Some(tracer) => tracer,
                    });
                }
            }
            "global" if names.is_empty() => is_global = true,
            _ => return Err(badarg()),
        }
        names.push(name);
    }
    // Port of erts/emulator/beam/erl_bif_trace.c:334-475 (trace_pattern), OTP-29.1.1.
    let trace_flags = crate::trace_bp::TracePatternFlags {
        breakpoint: names.iter().any(|name| name != "global"),
        local: names.iter().any(|name| name == "local"),
        meta: names.iter().any(|name| name == "meta"),
        call_count: names.iter().any(|name| name == "call_count"),
        call_time: names.iter().any(|name| name == "call_time"),
        call_memory: names.iter().any(|name| name == "call_memory"),
    };
    let mut match_spec = None;
    let on = if pattern == Term::atom(arinsal_term::atoms::FALSE) {
        crate::trace_bp::BreakOp::Nop
    } else if pattern == Term::atom(arinsal_term::atoms::TRUE) || pattern == Term::NIL {
        crate::trace_bp::BreakOp::Set
    } else if pattern == Term::atom(arinsal_term::atoms::RESTART) {
        crate::trace_bp::BreakOp::Restart
    } else if pattern == Term::atom(arinsal_term::atoms::PAUSE) {
        crate::trace_bp::BreakOp::Pause
    } else {
        let program = compile_trace_pattern(pattern, None)?;
        let owned = arinsal_term::to_owned(pattern).map_err(|_| badarg())?;
        match_spec = Some(Arc::new(trace_bp::MatchSpec::new(owned, program)));
        crate::trace_bp::BreakOp::Set
    };
    if match_spec.is_some()
        && !trace_flags.local
        && !trace_flags.meta
        && (trace_flags.call_count || trace_flags.call_time || trace_flags.call_memory)
    {
        return Err(badarg());
    }
    if atom_name(spec).as_deref() == Some("on_load") {
        // Port of erts/emulator/beam/erl_bif_trace.c:465-468, OTP-29.1.1.
        crate::trace_bp::change_on_load(
            trace_session,
            on,
            trace_flags,
            match_spec,
            &meta_tracer.unwrap_or_default(),
        );
        return Ok((Term::small(0).expect("zero matches"), None));
    }
    let (mfa, specified) = trace_bp::get_bp_mfa(spec).ok_or_else(badarg)?;
    let (count, finish) = erts_set_trace_pattern(
        trace_session,
        &mfa,
        specified,
        match_spec.as_ref(),
        match_spec.as_ref(),
        on,
        trace_flags,
        &meta_tracer.unwrap_or_default(),
    );
    Ok((
        Term::small(count as i64).expect("matched function count"),
        Some(finish),
    ))
}

/// Stage the local and export matches of one session's trace pattern.
// Port of erts/emulator/beam/erl_bif_trace.c:2621 (erts_set_trace_pattern), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The arguments of erts_set_trace_pattern.
pub(crate) fn erts_set_trace_pattern(
    session: &SessionRef,
    mfa: &ErtsCodeMfa,
    specified: usize,
    match_spec: Option<&Arc<trace_bp::MatchSpec>>,
    meta_match_spec: Option<&Arc<trace_bp::MatchSpec>>,
    on: BreakOp,
    trace_flags: trace_bp::TracePatternFlags,
    meta_tracer: &crate::trace::Tracer,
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
        session.key(),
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
        let pattern = session.on_load.read().unwrap();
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
        true
    });
}
