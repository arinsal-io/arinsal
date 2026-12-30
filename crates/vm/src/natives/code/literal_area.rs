//! The literal area collector: copy requests, the release area switch, the block counter of the
//! schedulers and the queueing of retired literal areas.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (erts_literal_area_collector,
//! later_literal_area_switch, init_release_literal_areas, publish_new_info,
//! erts_block_release_literal_area, erts_unblock_release_literal_area,
//! erts_queue_release_literals, erts_literal_area_collector_send_copy_request_3,
//! erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.

use super::raw;
use crate::Pid;
use crate::Process;
use crate::natives::bif::{
    erts_bif_prep_error, erts_bif_prep_trap_ret, erts_bif_prep_yield_return, erts_bif_yield_ret,
};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::exc::{EXC_BADARG, EXC_NOTSUP};
use arinsal_term::{ErtsCodePtr, Term, atoms};
use arinsal_thr_progress::erts_cache_aligned;

static WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT: crate::export::ExportPtr =
    crate::export::ExportPtr::new();

pub(crate) static ERTS_LITERAL_AREA_COLLECTOR: crate::erl_process::ProcStatic =
    crate::erl_process::ProcStatic::new();

erts_cache_aligned! {
    static LATER_LITERAL_AREA_SWITCH: crate::ErtsThrPrgrLaterOp = crate::ErtsThrPrgrLaterOp::new();
}

/// Initialize the `erts_internal` continuation installed by `init_release_literal_areas`.
// Port of erts/emulator/beam/beam_bif_load.c:1575,1604 (init_release_literal_areas), OTP-29.1.1.
pub(super) fn init_release_literal_areas() {
    crate::export::export_put_into(
        &WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT,
        "erts_internal",
        "wait_release_literal_area_switch",
        1,
    );
}

fn wait_release_literal_area_switch_export() -> &'static arinsal_term::ExportEntry {
    WAIT_RELEASE_LITERAL_AREA_SWITCH_EXPORT.get()
}

// Port of erts/emulator/beam/beam_bif_load.c:1758,1804 (`BIF_P != erts_literal_area_collector`),
// OTP-29.1.1.
fn literal_collector(p: &Process) -> bool {
    ERTS_LITERAL_AREA_COLLECTOR
        .get()
        .is_some_and(|collector| p.is_process(collector))
}

// Port of erts/emulator/beam/beam_bif_load.c:1794
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
// Persistent-term and purged-module literal areas share the collector queue.
fn release_area_switch(p: &mut crate::CP<'_>) -> Term {
    if !literal_collector(p.process()) {
        return erts_bif_prep_error(p, EXC_NOTSUP);
    }
    match p.process().persistent_terms().collector_switch() {
        arinsal_pterm::RlaSwitch::Done => Term::atom(arinsal_term::atoms::FALSE),
        arinsal_pterm::RlaSwitch::Publish { new_area } => {
            // publish_new_info (beam_bif_load.c:1835-1861): resume after thread progress, so
            // every scheduler has observed the new area and block index before scanning.
            crate::erts_schedule_thr_prgr_later_op(
                rla_resume,
                std::ptr::null_mut(),
                LATER_LITERAL_AREA_SWITCH.as_list_node(),
            );
            crate::suspend::suspend_self(p);
            if new_area {
                // `ERTS_BIF_YIELD_RETURN(BIF_P, am_true)`.
                return erts_bif_prep_yield_return(p, Term::atom(arinsal_term::atoms::TRUE));
            }
            // `ERTS_VBUMP_ALL_REDS` + `BIF_TRAP0` to this BIF.
            erts_bif_yield_ret(
                p,
                crate::bif_table::BIF_ERTS_LITERAL_AREA_COLLECTOR_RELEASE_AREA_SWITCH_0,
                &[],
            )
        }
        // `BIF_TRAP1(wait_release_literal_area_switch, BIF_P, am_copy_literals)`.
        arinsal_pterm::RlaSwitch::Wait => erts_bif_prep_trap_ret(
            p,
            wait_release_literal_area_switch_export(),
            &[Term::atom(arinsal_term::atoms::COPY_LITERALS)],
        ),
    }
}

/// Resume the collector when `publish_new_info` passes thread progress.
// Port of erts/emulator/beam/beam_bif_load.c:1609 (rla_resume), OTP-29.1.1.
fn rla_resume(_data: *mut ()) {
    let collector = ERTS_LITERAL_AREA_COLLECTOR
        .get()
        .expect("the system collector");
    crate::erl_process::erts_scheduler()
        .erts_resume_process_locked(collector, &mut collector.lock_status());
}

/// Block literal-area release on the current normal scheduler.
// Port of erts/emulator/beam/beam_bif_load.c:1654 (erts_block_release_literal_area), OTP-29.1.1.
pub(crate) fn erts_block_release_literal_area() -> u32 {
    let sched_ix = crate::erts_get_scheduler_id()
        .checked_sub(1)
        .expect("erts_block_release_literal_area requires a normal scheduler");
    arinsal_pterm::global_store().block_release(sched_ix)
}

/// Undo [`erts_block_release_literal_area`] and wake the collector when the wait counter hits zero.
// Port of erts/emulator/beam/beam_bif_load.c:1693 (erts_unblock_release_literal_area), OTP-29.1.1.
pub(crate) fn erts_unblock_release_literal_area(sched_block_ix: u32) {
    if arinsal_pterm::global_store().unblock_release(sched_block_ix) {
        let sched_id = crate::erts_get_scheduler_id().max(1);
        // Port of erts/emulator/beam/beam_bif_load.c:1720 (erts_unblock_release_literal_area),
        // OTP-29.1.1.
        raw::schedule_wakeup_literal_area_collector(sched_id);
    }
}

// Port of erts/emulator/beam/beam_bif_load.c:1683 (wakeup_literal_area_collector), OTP-29.1.1.
pub(super) fn wakeup_literal_area_collector(_arg: *mut std::ffi::c_void) {
    let collector = ERTS_LITERAL_AREA_COLLECTOR
        .get()
        .expect("the system collector");
    crate::erts_queue_message(
        collector,
        0,
        crate::erts_alloc_message(0),
        Term::atom(atoms::COPY_LITERALS),
        Term::atom(atoms::SYSTEM),
        None,
    );
}

/// Queue a `copy_literals` message to `erts_literal_area_collector` after pushing a retired area.
// Port of erts/emulator/beam/beam_bif_load.c:2358-2372 (erts_queue_release_literals), OTP-29.1.1.
pub(crate) fn notify_release_literals(c_p: Option<&Process>) {
    let Some(collector) = ERTS_LITERAL_AREA_COLLECTOR.get() else {
        return;
    };
    let mut mp = crate::erts_alloc_message(0);
    mp.message_words_mut()
        .set_token(Term::atom(atoms::UNDEFINED));
    let msg = Term::atom(atoms::COPY_LITERALS);
    match c_p {
        None => {
            crate::erts_queue_message(collector, 0, mp, msg, Term::atom(atoms::SYSTEM), None);
        }
        Some(c_p) => {
            let locks = if std::ptr::eq(c_p, &**collector) {
                crate::ERTS_PROC_LOCK_MAIN
            } else {
                0
            };
            crate::erts_queue_proc_message(c_p, collector, locks, mp, msg, None);
        }
    }
}

/// Queue a retired literal area and notify `erts_literal_area_collector`.
// Port of erts/emulator/beam/beam_bif_load.c:2341 (erts_queue_release_literals), OTP-29.1.1.
pub(super) fn erts_queue_release_literals(
    c_p: Option<&Process>,
    literals: arinsal_term::LiteralAreaOwner,
) {
    arinsal_pterm::global_store().retire_module_area(literals);
    notify_release_literals(c_p);
}

// Port of erts/emulator/beam/beam_bif_load.c:1750
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
fn send_copy_request(c_p: *mut Process, [to, area, how]: [Term; 3]) -> Term {
    use crate::proc_create::raw;
    let p = &mut crate::CP::bif_p(c_p.cast());
    if !literal_collector(p.process()) {
        return erts_bif_prep_error(p, EXC_NOTSUP);
    }
    let requester = p.pid();
    let Some(target) = Pid::from_term(to) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let mut tmp_heap = [0; 4];
    let req_id = arinsal_term::raw::Uninit::from(&mut tmp_heap[..]).tuple3_at(area, how, to);
    raw::with_proc_sched_data(c_p, |esdp| {
        let how = how.as_atom();
        if how == Some(atoms::INIT) {
            crate::erl_proc_sig_queue::handle::adj_msgq::erts_proc_sig_send_cla_request(
                p.process(),
                target,
                req_id,
            );
        } else if matches!(how, Some(atoms::CHECK_GC | atoms::NEED_GC)) {
            // Port of erts/emulator/beam/erl_process.c (erts_schedule_cla_gc), OTP-29.1.1.
            let check = Term::atom(if how == Some(atoms::CHECK_GC) {
                atoms::TRUE
            } else {
                atoms::FALSE
            });
            let mut task = Some(crate::SysTask::new(
                crate::signals::ErtsProcSysTaskType::CopyLiteralArea,
                Term::NIL,
                requester.into(),
                Term::atom(atoms::COPY_LITERALS),
                req_id,
                [check, Term::NON_VALUE],
            ));
            let rejected = crate::erts_proc_lookup_raw(target, |target| {
                crate::erts_schedule_cla_gc(target, task.take().unwrap())
            });
            let task = match rejected {
                Some(Ok(())) => None,
                Some(Err(refused)) => Some(refused.task),
                None => task,
            };
            if let Some(task) = task {
                crate::signals::notify_sys_task_executed(c_p, esdp, task, Term::atom(atoms::OK));
            }
        } else {
            return erts_bif_prep_error(p, EXC_BADARG);
        }
        Term::atom(atoms::OK)
    })
}

/// `erts_literal_area_collector:send_copy_request/3`.
// Port of erts/emulator/beam/beam_bif_load.c
// (erts_literal_area_collector_send_copy_request_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_literal_area_collector_send_copy_request_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let args = crate::bif_table::bif_args::<3>(reg);
    send_copy_request(c_p.cast(), args)
}

/// `erts_literal_area_collector:release_area_switch/0`.
// Port of erts/emulator/beam/beam_bif_load.c
// (erts_literal_area_collector_release_area_switch_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_literal_area_collector_release_area_switch_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    release_area_switch(p)
}
