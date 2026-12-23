//! The scheduler and run-queue blocks of the crash dump: `=scheduler`, `=dirty_cpu_scheduler`,
//! `=dirty_io_scheduler` and the run-queue lines they and `=dirty_*_run_queue` hold.
// Port of erts/emulator/beam/erl_process.c (erts_print_scheduler_info,
// erts_print_run_queue_info, print_current_process_info, erts_pre_init_process:
// erts_aux_work_flag_descr), OTP-29.1.1.

use std::io::Write;
use std::sync::atomic::Ordering;

use super::balance::{
    FLG_CHK_CPU_BIND, FLG_EXEC, FLG_HALFTIME_OUT_OF_WORK, FLG_INACTIVE, FLG_MISC_OP, FLG_MSB_EXEC,
    FLG_NONEMPTY, FLG_OUT_OF_WORK, FLG_SUSPENDED, IMMIGRATE_SHFT, PRIO_LEVELS, PROC_PRIO_LEVELS,
};
use super::run_queue::ErtsRunQueue;
use super::ssi;
use crate::ErtsSchedulerData;
use crate::erl_printf::{erts_print, erts_printf_buf, erts_println};
use crate::sys_signals::ErtsSysCaught;
use arinsal_erts_process::SchedulerType;

/// `ERTS_SSI_FLGS_MAX`.
const ERTS_SSI_FLGS_MAX: u32 = 6;

/// `erts_aux_work_flag_descr[ERTS_SSI_AUX_WORK_NO_FLAGS]`, indexed by
/// `ERTS_SSI_AUX_WORK_*_IX`.
// Port of erts/emulator/beam/erl_process.c (erts_pre_init_process) and erl_process.h:298-317
// (ERTS_SSI_AUX_WORK_*_IX), OTP-29.1.1.
const ERTS_AUX_WORK_FLAG_DESCR: [&str; 19] = [
    "DELAYED_AW_WAKEUP",
    "DD",
    "DD_THR_PRGR",
    "FIX_ALLOC_DEALLOC",
    "FIX_ALLOC_LOWER_LIM",
    "THR_PRGR_LATER_OP",
    "CNCLD_TMRS",
    "CNCLD_TMRS_THR_PRGR",
    "ASYNC_READY",
    "ASYNC_READY_CLEAN",
    "MISC_THR_PRGR",
    "MISC",
    "SET_TMO",
    "MSEG_CACHE_CHECK",
    "YIELD",
    "REAP_PORTS",
    "DEBUG_WAIT_COMPLETED",
    // Beyond erts: the optimizing tier's sample ring.
    "TIER2",
    // Beyond erts: the look at the free blocks of the allocators.
    "FREE_PAGES",
];

/// `ERTS_RUNQ_FLG_MAX`: `ERTS_RUNQ_FLG_BASE2 + 12`.
const ERTS_RUNQ_FLG_MAX: u32 = FLG_OUT_OF_WORK.trailing_zeros() + 12;

/// `erts_print_scheduler_info(to, to_arg, esdp)`.
// Port of erts/emulator/beam/erl_process.c (erts_print_scheduler_info), OTP-29.1.1.
pub(crate) fn erts_print_scheduler_info(
    to: &mut impl Write,
    esdp: &ErtsSchedulerData,
) -> Result<(), ErtsSysCaught> {
    let no_schedulers = super::erts_no_schedulers();
    match esdp.sched_type {
        SchedulerType::Normal => {
            erts_println!(to, "=scheduler:{}", esdp.no());
        }
        SchedulerType::DirtyCpu => {
            erts_println!(to, "=dirty_cpu_scheduler:{}", esdp.dirty_no + no_schedulers);
        }
        SchedulerType::DirtyIo => {
            erts_println!(
                to,
                "=dirty_io_scheduler:{}",
                esdp.dirty_no + no_schedulers + super::erts_dirty_cpu_schedulers().len()
            );
        }
    }

    // erts_atomic32_read_dirty(&esdp->ssi->flags)
    let mut flg = esdp.ssi.flags.load(Ordering::Relaxed);
    erts_printf_buf(to, b"Scheduler Sleep Info Flags: ");
    let mut i = 0;
    while i < ERTS_SSI_FLGS_MAX && flg != 0 {
        let chk = 1u32 << i;
        if flg & chk != 0 {
            match chk {
                ssi::ERTS_SSI_FLG_SLEEPING => {
                    erts_printf_buf(to, b"SLEEPING");
                }
                ssi::ERTS_SSI_FLG_POLL_SLEEPING => {
                    erts_printf_buf(to, b"POLL_SLEEPING");
                }
                ssi::ERTS_SSI_FLG_TSE_SLEEPING => {
                    erts_printf_buf(to, b"TSE_SLEEPING");
                }
                ssi::ERTS_SSI_FLG_WAITING => {
                    erts_printf_buf(to, b"WAITING");
                }
                ssi::ERTS_SSI_FLG_SUSPENDED => {
                    erts_printf_buf(to, b"SUSPENDED");
                }
                ssi::ERTS_SSI_FLG_MSB_EXEC => {
                    erts_printf_buf(to, b"MSB_EXEC");
                }
                _ => {
                    erts_print!(to, "UNKNOWN({})", flg as i32);
                }
            }
            if flg > chk {
                erts_printf_buf(to, b" | ");
            }
            flg -= chk;
        }
        i += 1;
    }
    erts_printf_buf(to, b"\n");

    let mut flg = esdp.ssi.aux_work.load(Ordering::Relaxed);
    erts_printf_buf(to, b"Scheduler Sleep Info Aux Work: ");
    let mut i = 0;
    while i < ERTS_AUX_WORK_FLAG_DESCR.len() && flg != 0 {
        let chk = 1u32 << i;
        if flg & chk != 0 {
            erts_printf_buf(to, ERTS_AUX_WORK_FLAG_DESCR[i].as_bytes());
            if flg > chk {
                erts_printf_buf(to, b" | ");
            }
            flg -= chk;
        }
        i += 1;
    }
    erts_printf_buf(to, b"\n");

    if esdp.sched_type == SchedulerType::Normal {
        erts_printf_buf(to, b"Current Port: ");
        if let Some(id) = super::raw::current_port_id(esdp) {
            erts_printf_buf(to, &crate::erl_printf::printf_t(id, -1));
        }
        erts_printf_buf(to, b"\n");

        erts_print_run_queue_info(to, esdp.run_queue);
    }

    // "This *MUST* to be the last information in scheduler block".
    print_current_process_info(to, esdp)
}

/// `erts_print_run_queue_info(to, to_arg, run_queue)`.
// Port of erts/emulator/beam/erl_process.c (erts_print_run_queue_info), OTP-29.1.1.
pub(crate) fn erts_print_run_queue_info(to: &mut impl Write, run_queue: &ErtsRunQueue) {
    const PRIO_NAMES: [&str; PROC_PRIO_LEVELS] = ["Max ", "High ", "Normal ", "Low "];
    for (i, name) in PRIO_NAMES.iter().enumerate() {
        erts_println!(
            to,
            "Run Queue {name}Length: {}",
            run_queue.procs.prio_info[i].len.load(Ordering::Relaxed)
        );
    }
    erts_println!(
        to,
        "Run Queue Port Length: {}",
        run_queue.ports.info.len.load(Ordering::Relaxed)
    );

    let mut flg = run_queue.flags.load(Ordering::Relaxed);
    erts_printf_buf(to, b"Run Queue Flags: ");
    let emigrate_shft = PRIO_LEVELS as u32;
    let evacuate_shft = IMMIGRATE_SHFT + PRIO_LEVELS as u32;
    let mut i = 0;
    while i < ERTS_RUNQ_FLG_MAX && flg != 0 {
        let chk = 1u32 << i;
        if flg & chk != 0 {
            // `(1 << PRIORITY_*)` and its migration shifts; the port bit and the shifted port
            // bits fall into the UNKNOWN default, as in erts.
            let prio_name = |shft: u32| -> Option<&'static str> {
                (shft..shft + PROC_PRIO_LEVELS as u32)
                    .contains(&i)
                    .then(|| ["MAX", "HIGH", "NORMAL", "LOW"][(i - shft) as usize])
            };
            let text = if let Some(name) = prio_name(0) {
                Some(("NONEMPTY_", name))
            } else if let Some(name) = prio_name(emigrate_shft) {
                Some(("EMIGRATE_", name))
            } else if let Some(name) = prio_name(IMMIGRATE_SHFT) {
                Some(("IMMIGRATE_", name))
            } else if let Some(name) = prio_name(evacuate_shft) {
                Some(("EVACUATE_", name))
            } else {
                match chk {
                    FLG_OUT_OF_WORK => Some(("", "OUT_OF_WORK")),
                    FLG_HALFTIME_OUT_OF_WORK => Some(("", "HALFTIME_OUT_OF_WORK")),
                    FLG_SUSPENDED => Some(("", "SUSPENDED")),
                    FLG_CHK_CPU_BIND => Some(("", "CHK_CPU_BIND")),
                    FLG_INACTIVE => Some(("", "INACTIVE")),
                    FLG_NONEMPTY => Some(("", "NONEMPTY")),
                    FLG_EXEC => Some(("", "EXEC")),
                    FLG_MSB_EXEC => Some(("", "MSB_EXEC")),
                    FLG_MISC_OP => Some(("", "MISC_OP")),
                    _ => None,
                }
            };
            match text {
                Some((prefix, name)) => {
                    erts_print!(to, "{prefix}{name}");
                }
                None => {
                    erts_print!(to, "UNKNOWN({})", flg as i32);
                }
            }
            if flg > chk {
                erts_printf_buf(to, b" | ");
            }
            flg -= chk;
        }
        i += 1;
    }
    erts_printf_buf(to, b"\n");
}

/// `print_current_process_info(to, to_arg, esdp)`.
// Port of erts/emulator/beam/erl_process.c (print_current_process_info), OTP-29.1.1.
fn print_current_process_info(
    to: &mut impl Write,
    esdp: &ErtsSchedulerData,
) -> Result<(), ErtsSysCaught> {
    erts_printf_buf(to, b"Current Process: ");
    let current = esdp.current_process();
    let Some(p) = current.as_ref().map(super::ProcPtr::process).filter(|p| {
        // !ERTS_IS_PROC_SENSITIVE(p)
        !crate::trace::is_sensitive(p)
    }) else {
        erts_printf_buf(to, b"\n");
        return Ok(());
    };
    let flg = p.proc_state().read_nob();
    erts_printf_buf(
        to,
        &crate::erl_printf::printf_t(arinsal_term::Term::from(p.pid()), -1),
    );
    erts_printf_buf(to, b"\n");

    erts_printf_buf(to, b"Current Process State: ");
    crate::erl_process_dump::erts_dump_process_state(to, flg);

    erts_printf_buf(to, b"Current Process Internal State: ");
    crate::erl_process_dump::erts_dump_extended_process_state(to, flg);

    let pc = crate::beam_ranges::erts_tier2_code_pc(p.heap.abi.i.addr());
    erts_print!(to, "Current Process Program counter: {pc:#018x} (");
    crate::natives::proc::print_function_from_pc(to, pc);
    erts_printf_buf(to, b")\n");

    erts_printf_buf(to, b"Current Process Limited Stack Trace:\n");
    crate::erl_process_dump::erts_limited_stack_trace(to, p)
}

/// `ERTS_DIRTY_CPU_RUNQ` / `ERTS_DIRTY_IO_RUNQ`.
// Port of erts/emulator/beam/erl_process.h (ERTS_DIRTY_CPU_RUNQ, ERTS_DIRTY_IO_RUNQ),
// OTP-29.1.1. Only the crash dump's scheduler section uses it, which Darwin leaves out.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn erts_dirty_runq(kind: super::DirtyKind) -> &'static ErtsRunQueue {
    super::run_queue::dirty_run_queue(kind)
}
