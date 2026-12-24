//! Scheduling of BIFs through `ErtsNativeFunc`, and the calls of dirty BIFs.
//!
//! Port of erts/emulator/beam/bif.c (schedule, dirty_bif_result, dirty_bif_trap,
//! dirty_bif_exception, erts_schedule_bif, erts_reschedule_bif, call_bif, erts_call_dirty_bif),
//! OTP-29.1.1.

use super::bif_h::bif_error;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;

// Scheduling of BIFs via ErtsNativeFunc.
// Port of erts/emulator/beam/bif.c:5583-5851 (schedule, dirty_bif_result, dirty_bif_trap,
// dirty_bif_exception, erts_schedule_bif, call_bif, erts_call_dirty_bif), OTP-29.1.1.

/// `ERTS_SCHED_BIF_TRAP_MARKER`: `nep->func` while a scheduled BIF runs; a BIF that reschedules
/// itself overwrites it, an ordinary trap leaves it.
const ERTS_SCHED_BIF_TRAP_MARKER: usize = 1;

/// Port of erts/emulator/beam/bif.c:5589 (schedule), OTP-29.1.1: `erts_nfunc_schedule` with
/// `BeamOpCodeAddr(op_call_bif_W)`.
#[allow(clippy::too_many_arguments)]
fn schedule(
    nep: &mut crate::erl_nfunc_sched::ErtsNativeFunc,
    first: Option<(
        &arinsal_term::ErtsCodeMfa,
        usize,
        *const arinsal_term::ErtsCodeMfa,
    )>,
    used_proc: crate::erl_nfunc_sched::UsedProc<'_>,
    reg: &mut [Term],
    (dfunc, ifunc): (usize, usize),
    (module, function): (Term, Term),
    argv: (*const Term, usize),
) {
    crate::erl_nfunc_sched::erts_nfunc_schedule(
        nep,
        first,
        used_proc,
        (reg.as_mut_ptr(), reg.len()),
        (arinsal_term::OP_CALL_BIF_W, dfunc, ifunc),
        (module, function),
        argv,
    );
}

/// `erts_internal:dirty_bif_result/1`: the value a dirty BIF returned, on the normal scheduler.
// Port of erts/emulator/beam/bif.c:5605 (dirty_bif_result), OTP-29.1.1.
extern "C" fn dirty_bif_result(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [result] = bif_args::<1>(reg);
    let p = &mut crate::CP::bif_p(c_p);
    let mut current = p.heap().abi.current;
    let nep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(p.psd_mut())
        .expect("dirty_bif_result with a wrapper");
    crate::erl_nfunc_sched::erts_nfunc_restore(&mut current, nep);
    p.heap_mut().abi.current = current;
    result
}

/// `erts_internal:dirty_bif_trap/N`: a dirty BIF did an ordinary trap; continue at its `i`.
// Port of erts/emulator/beam/bif.c:5612 (dirty_bif_trap), OTP-29.1.1.
extern "C" fn dirty_bif_trap(c_p: *mut ProcessHeader, _reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let mut current = p.heap().abi.current;
    let arity = usize::from(p.heap().abi.arity);
    let nep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(p.psd_mut())
        .expect("dirty_bif_trap with a wrapper");
    // Arity and argument registers already set correct by erts_call_dirty_bif.
    debug_assert_eq!(arity, nep.trampoline.info.mfa.arity);
    let func = nep.func;
    crate::erl_nfunc_sched::erts_nfunc_restore(&mut current, nep);
    p.heap_mut().abi.current = current;
    p.heap_mut().abi.i = arinsal_term::ErtsCodePtr::from_addr(func);
    p.heap_mut().abi.exc.freason = arinsal_term::exc::TRAP;
    Term::NON_VALUE
}

/// `erts_internal:dirty_bif_exception/2`: raise what a dirty BIF raised, with the original
/// call restored in handle_error.
// Port of erts/emulator/beam/bif.c:5632 (dirty_bif_exception), OTP-29.1.1.
extern "C" fn dirty_bif_exception(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [freason, fvalue] = bif_args::<2>(reg);
    let freason = freason
        .as_small()
        .expect("dirty_bif_exception freason is a small") as u64;
    crate::CP::bif_p(c_p).heap_mut().abi.exc.fvalue = fvalue;
    // Restore orig info for error and clear nif wrapper in handle_error().
    bif_error(c_p, freason | arinsal_term::exc::EXF_RESTORE_NFUNC)
}

/// Port of erts/emulator/beam/bif.c:5650 (erts_schedule_bif), OTP-29.1.1: schedule `bif` as the
/// process's next call (on a dirty scheduler of `sched_type`, or through [`call_bif`] on a
/// normal one), with the `argc` terms at `argv` as its arguments; `argc < 0` reschedules the
/// original call `mfa`. `proc` is the BIF's `c_p`: the process itself, or a dirty shadow
/// process standing for it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn erts_schedule_bif(
    proc: *mut ProcessHeader,
    argv: *const Term,
    i: ErtsCodePtr,
    mfa: &'static arinsal_term::ErtsCodeMfa,
    bif: crate::bif_table::Bif,
    sched_type: crate::SchedulerType,
    module: Term,
    func: Term,
    argc: i32,
) -> Term {
    use crate::{SchedulerType, psflg};
    let p = &mut crate::CP::bif_p(proc);
    // dbif - direct bif, ibif - indirect bif.
    let (set, dbif, ibif) = match sched_type {
        SchedulerType::DirtyCpu => (psflg::DIRTY_CPU_PROC, bif as usize, 0),
        SchedulerType::DirtyIo => (psflg::DIRTY_IO_PROC, bif as usize, 0),
        SchedulerType::Normal => (
            arinsal_term::PsFlg::EMPTY,
            crate::bif_table::bif!(call_bif),
            bif as usize,
        ),
    };
    let (module, func, argc) = if argc < 0 {
        // Reschedule original call.
        (mfa.module, mfa.function, mfa.arity)
    } else {
        (module, func, argc as usize)
    };
    let argv = (argv, argc);
    // erl_nfunc_sched.c:erts_nfunc_schedule converts the word-sized MFA arity to int.
    let wrapper_argc = i32::try_from(mfa.arity).expect("BIF arity fits in int");
    if let Some(next) = crate::erl_nfunc_sched::shadow_next(p.process()) {
        crate::raw::dirty_shadow::with_main_lock(next, |c_p| {
            if next.is_exiting() {
                return;
            }
            crate::natives::raw::bset_proc_dirty_psflg(c_p, set);
            // erts_nfunc_schedule: `esdp = erts_get_scheduler_data()` (the dirty scheduler),
            // `reg = esdp->registers->x_reg_array.d`.
            let reg = crate::erts_get_scheduler_data(crate::beam_common::erts_sched_x_reg_array)
                .expect("a dirty BIF runs on a dirty scheduler");
            let current = crate::natives::raw::nfunc_current(c_p);
            let nep = std::ptr::from_mut(crate::erl_nfunc_sched::erts_get_proc_nfunc(
                crate::natives::raw::nfunc_psd(c_p),
                wrapper_argc,
            ));
            let first =
                (crate::erl_nfunc_sched::nfunc_at(nep).argc < 0).then(|| (mfa, i.addr(), current));
            let abi = &mut p.heap_mut().abi;
            schedule(
                crate::erl_nfunc_sched::nfunc_at(nep),
                first,
                crate::erl_nfunc_sched::UsedProc {
                    i: &mut abi.i,
                    arity: &mut abi.arity,
                    freason: &mut abi.exc.freason,
                },
                reg,
                (dbif, ibif),
                (module, func),
                argv,
            );
        });
    } else {
        crate::natives::nif::bset_running_dirty_psflg(p, set);
        // Port of erts/emulator/beam/erl_nfunc_sched.c:93 (erts_nfunc_schedule:
        // `ERTS_VBUMP_ALL_REDS(c_p)` on a normal scheduler), OTP-29.1.1.
        crate::bif_traps::vbump_all_reds(p);
        // erts_nfunc_schedule: `esdp = erts_proc_sched_data(c_p)`,
        // `reg = esdp->registers->x_reg_array.d`.
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
        let current = p.heap().abi.current;
        let nep = std::ptr::from_mut(crate::erl_nfunc_sched::erts_get_proc_nfunc(
            p.psd_mut(),
            wrapper_argc,
        ));
        let first =
            (crate::erl_nfunc_sched::nfunc_at(nep).argc < 0).then(|| (mfa, i.addr(), current));
        let abi = &mut p.heap_mut().abi;
        schedule(
            crate::erl_nfunc_sched::nfunc_at(nep),
            first,
            crate::erl_nfunc_sched::UsedProc {
                i: &mut abi.i,
                arity: &mut abi.arity,
                freason: &mut abi.exc.freason,
            },
            reg,
            (dbif, ibif),
            (module, func),
            argv,
        );
    }
    Term::NON_VALUE
}

/// Port of erts/emulator/beam/bif.h:567 (erts_reschedule_bif), OTP-29.1.1: reschedule the
/// original call `mfa` as `dbf` on a dirty scheduler of `sched_type` (`argc = -1`).
pub(crate) fn erts_reschedule_bif(
    proc: *mut ProcessHeader,
    argv: *mut Term,
    i: ErtsCodePtr,
    mfa: &'static arinsal_term::ErtsCodeMfa,
    dbf: crate::bif_table::Bif,
    sched_type: crate::SchedulerType,
) -> Term {
    erts_schedule_bif(
        proc,
        argv,
        i,
        mfa,
        dbf,
        sched_type,
        Term::NON_VALUE,
        Term::NON_VALUE,
        -1,
    )
}

/// The `dfunc` of a BIF scheduled on a normal scheduler: calls the BIF in `nep->func`.
// Port of erts/emulator/beam/bif.c:5741 (call_bif), OTP-29.1.1.
extern "C" fn call_bif(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr) -> Term {
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i.addr());
    let bif = crate::bif_table::bif_at(crate::erl_nfunc_sched::nfunc_at(nep).func);
    crate::erl_nfunc_sched::nfunc_at(nep).func = ERTS_SCHED_BIF_TRAP_MARKER;
    let ret = bif(c_p, reg, i);
    let p = &mut crate::CP::bif_p(c_p);
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    if ret != Term::NON_VALUE {
        crate::erl_nfunc_sched::erts_nfunc_restore(&mut p.heap_mut().abi.current, ep);
    } else if p.heap().abi.exc.freason != arinsal_term::exc::TRAP {
        // Restore in handle_error().
        p.heap_mut().abi.exc.freason |= arinsal_term::exc::EXF_RESTORE_NFUNC;
    } else if ep.func == ERTS_SCHED_BIF_TRAP_MARKER {
        // BIF did an ordinary trap...
        crate::erl_nfunc_sched::erts_nfunc_restore(&mut p.heap_mut().abi.current, ep);
    }
    // else: BIF rescheduled itself using erts_schedule_bif().
    ret
}

/// `erts_call_dirty_bif`: the BIF at `I` (its `ErtsNativeFunc` wrapper) called by the dirty
/// scheduler `esdp` for `process`, whose MAIN `main` holds: `nep->func =
/// ERTS_SCHED_BIF_TRAP_MARKER`, `bf = nep->trampoline.dfunc`, the dirty flags cleared and the
/// shadow set up from `c_p`; MAIN is released around `(*bf)(dirty_shadow_proc, reg, I)` and
/// taken again, then the outcome moves to `c_p` unless it is exiting, and the shadow is flushed.
// Port of erts/emulator/beam/bif.c:5760-5850 (erts_call_dirty_bif), OTP-29.1.1.
pub(crate) fn erts_call_dirty_bif<'p>(
    esdp: &crate::process::ErtsSchedulerData,
    process: &'p crate::ProcRef,
    mut main: crate::MainLock<'p>,
    i: usize,
) -> (crate::MainLock<'p>, bool) {
    let sched = crate::erts_sched_registers(esdp);
    let c_p = crate::process::CP::new(process, &mut main);
    let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i);
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    ep.func = ERTS_SCHED_BIF_TRAP_MARKER;
    let bf = crate::bif_table::bif_at(ep.trampoline.dfunc);
    // `c_p->arity` / `nep->argc` after erts_nfunc_schedule; `reg` is `esdp->registers`.
    // erts_atomic32_read_band_mb(&c_p->state, ~(DIRTY_CPU_PROC | DIRTY_IO_PROC)).
    c_p.state()
        .read_band_mb(!(crate::psflg::DIRTY_CPU_PROC | crate::psflg::DIRTY_IO_PROC));
    let mut shadow = crate::erl_nfunc_sched::erts_make_dirty_shadow_proc(sched, &c_p);
    crate::raw::dirty_shadow::dirty_bif_call_state(&mut shadow.c_p(), &c_p);
    // erts_proc_unlock(c_p, ERTS_PROC_LOCK_MAIN).
    drop(main);
    let header = std::ptr::from_mut(&mut *shadow).cast::<ProcessHeader>();
    let result = crate::process::erts_dirty_sched_x_reg_array(|reg| {
        bf(
            header,
            reg.as_mut_ptr(),
            arinsal_term::ErtsCodePtr::from_addr(i),
        )
    });
    // erts_proc_lock(c_p, ERTS_PROC_LOCK_MAIN).
    let mut main = process.lock_main();
    let mut c_p = crate::process::CP::new(process, &mut main);
    let exiting = c_p.state().read_acqb().intersects(crate::psflg::EXITING);
    if !exiting {
        crate::process::erts_dirty_sched_x_reg_array(|reg| {
            let ep = crate::erl_nfunc_sched::nfunc_at(nep);
            let abi = &mut shadow.heap.abi;
            let shadow_i = abi.i.addr();
            let arity = usize::from(abi.arity);
            let freason = abi.exc.freason;
            let used_proc = crate::erl_nfunc_sched::UsedProc {
                i: &mut abi.i,
                arity: &mut abi.arity,
                freason: &mut abi.exc.freason,
            };
            let erts_internal = crate::atom_cache::put("erts_internal");
            if !result.is_non_value() {
                schedule(
                    ep,
                    None,
                    used_proc,
                    reg,
                    (crate::bif_table::bif!(dirty_bif_result), 0),
                    (erts_internal, crate::atom_cache::put("dirty_bif_result")),
                    (&result as *const Term, 1),
                );
            } else if freason != arinsal_term::exc::TRAP {
                let argv = [
                    Term::small(freason as i64).expect("freason <= MAX_SMALL"),
                    abi.exc.fvalue,
                ];
                schedule(
                    ep,
                    None,
                    used_proc,
                    reg,
                    (crate::bif_table::bif!(dirty_bif_exception), 0),
                    (erts_internal, crate::atom_cache::put("dirty_bif_exception")),
                    (argv.as_ptr(), argv.len()),
                );
            } else if ep.func == ERTS_SCHED_BIF_TRAP_MARKER {
                let argv = (reg.as_ptr(), arity);
                schedule(
                    ep,
                    None,
                    used_proc,
                    reg,
                    (crate::bif_table::bif!(dirty_bif_trap), shadow_i),
                    (erts_internal, crate::atom_cache::put("dirty_bif_trap")),
                    argv,
                );
            }
            let real = &mut c_p.heap_mut().abi;
            real.exc.freason = abi.exc.freason;
            real.exc.fvalue = abi.exc.fvalue;
            real.ftrace = abi.ftrace;
            real.i = abi.i;
            real.arity = abi.arity;
        });
    }
    crate::erl_nfunc_sched::erts_flush_dirty_shadow_proc(sched, shadow, &mut c_p);
    (main, exiting)
}
