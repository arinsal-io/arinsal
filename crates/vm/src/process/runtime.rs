//! Process inspection and status helpers ported from erl_process.c and erl_ptab.c.

use super::*;

/// Read a suspended process while holding its main process lock.
/// Port of erts/emulator/beam/erl_debugger.c:570-600, OTP-29.1.1.
pub(crate) fn inspect_suspended<R>(pid: Pid, inspect: impl FnOnce(&Process) -> R) -> Option<R> {
    if crate::suspend::suspend_total_of(pid) == 0 {
        return None;
    }
    let scheduler = crate::erl_process::erts_scheduler_if_started()?;
    scheduler.inspect_waiting(pid, |target| {
        if crate::suspend::suspend_total_of(pid) == 0 {
            return None;
        }
        Some(inspect(target))
    })?
}

/// Live pids in the node's process table.
///
/// Port of erts/emulator/beam/erl_ptab.c:1515 (`erts_ptab_processes_next`), OTP-29.1.1.
/// The process table is the set; spawn and exit do not maintain a second one.
pub(crate) fn process_pids() -> Vec<Pid> {
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return Vec::new();
    };
    let max = arinsal_term::ptab::process_table_layout().max();
    let mut pids = Vec::new();
    let mut index = 0u32;
    loop {
        let (batch, next) = scheduler.pids_in_table_range(index, max, 4096);
        pids.extend(batch);
        if next <= index || next >= max {
            break;
        }
        index = next;
    }
    pids
}

/// Whether `pid` is in the process table (`erts_proc_lookup`).
pub(crate) fn process_alive(pid: Pid) -> bool {
    crate::erl_process::erts_scheduler_if_started().is_some_and(|scheduler| scheduler.lookup(pid))
}

/// The status atom of a process state word.
// Port of erts/emulator/beam/erl_process.c (erts_process_state2status), OTP-29.1.1.
pub(crate) fn erts_process_state2status(state: arinsal_term::PsFlg) -> Term {
    use crate::psflg;
    use arinsal_term::atoms;

    Term::atom(if state.intersects(psflg::FREE) {
        atoms::FREE
    } else if state.intersects(psflg::EXITING) {
        atoms::EXITING
    } else if state.intersects(psflg::GC) {
        atoms::GARBAGE_COLLECTING
    } else if state.intersects(psflg::SUSPENDED) {
        atoms::SUSPENDED
    } else if state.intersects(
        psflg::RUNNING | psflg::RUNNING_SYS | psflg::DIRTY_RUNNING | psflg::DIRTY_RUNNING_SYS,
    ) {
        atoms::RUNNING
    } else if state.intersects(psflg::ACTIVE | psflg::ACTIVE_SYS | psflg::DIRTY_ACTIVE_SYS) {
        atoms::RUNNABLE
    } else {
        atoms::WAITING
    })
}

/// The status of `pid`: that of its state word while the process table has it, `free` while
/// a scheduler has it in `esdp->free_process`, `undefined` otherwise.
// Port of erts/emulator/beam/erl_process.c (erts_process_status), OTP-29.1.1.
pub(crate) fn erts_process_status(pid: Pid) -> Term {
    use arinsal_term::atoms;

    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return Term::atom(atoms::UNDEFINED);
    };
    if let Some(state) = scheduler.with_proc_state(pid, |state| state.read_acqb()) {
        return erts_process_state2status(state);
    }
    // The owner clears `free_process` under its run queue lock before it can pass the
    // thread progress that frees the process.
    let free = crate::sched_data_key::erts_normal_schedulers()
        .iter()
        .any(|esdp| {
            let _rq = esdp.runq().lock();
            esdp.free_process().is_some_and(|p| p.pid() == pid)
        });
    Term::atom(if free { atoms::FREE } else { atoms::UNDEFINED })
}
