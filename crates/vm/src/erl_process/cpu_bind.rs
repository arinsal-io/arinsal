// Port of erts/emulator/beam/erl_cpu_topology.c, OTP-29.1.1.

use super::{ErtsSchedulerData, Scheduler, balance, erts_get_scheduler_data, raw, run_queue, runq};
use arinsal_alloc::cpuinfo::Unbind;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `erts_is_scheduler_bound(esdp)`: `esdp->cpu_id >= 0`.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_is_scheduler_bound), OTP-29.1.1.
fn erts_is_scheduler_bound(esdp: &ErtsSchedulerData) -> bool {
    esdp.cpu_id.get() >= 0
}

/// Whether a thread created now must unbind itself: the creator is a bound scheduler.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_bind_atthrcreate_prepare),
// OTP-29.1.1.
pub(crate) fn erts_sched_bind_atthrcreate_prepare() -> bool {
    erts_get_scheduler_data(erts_is_scheduler_bound).unwrap_or(false)
}

/// Unbind the new thread from the CPU of the bound scheduler that created it.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_bind_atthrcreate_child),
// OTP-29.1.1.
pub(crate) fn erts_sched_bind_atthrcreate_child(unbind: bool) {
    if unbind {
        crate::natives::erl_cpu_topology::read_topology()
            .cpuinfo
            .unbind_bound_thr();
    }
}

/// Nothing to do in the creating thread.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_bind_atthrcreate_parent),
// OTP-29.1.1.
pub(crate) fn erts_sched_bind_atthrcreate_parent(_unbind: bool) {}

/// The binding state held across `fork()` by `erts_sched_bind_atfork_prepare`.
pub struct AtForkBinding {
    #[cfg(target_os = "linux")]
    unbind: bool,
    #[cfg(target_os = "linux")]
    cpuinfo_lock: Option<crate::natives::erl_cpu_topology::TopologyReadGuard>,
}

/// Prepare a fork by holding `cpuinfo_rwmtx` when the calling scheduler is CPU-bound.
// Port of erts/emulator/beam/erl_cpu_topology.c:812-819 (erts_sched_bind_atfork_prepare), OTP-29.1.1.
pub fn erts_sched_bind_atfork_prepare() -> AtForkBinding {
    #[cfg(target_os = "linux")]
    {
        let unbind = erts_get_scheduler_data(erts_is_scheduler_bound).unwrap_or(false);
        let lock = unbind.then(crate::natives::erl_cpu_topology::read_topology);
        AtForkBinding {
            unbind,
            cpuinfo_lock: lock,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = std::marker::PhantomData::<crate::Process>;
        AtForkBinding {}
    }
}

/// Restore the forked child's scheduler thread to the affinity inherited at VM startup.
// Port of erts/emulator/beam/erl_cpu_topology.c:822-830 (erts_sched_bind_atfork_child), OTP-29.1.1.
pub fn erts_sched_bind_atfork_child(binding: &AtForkBinding) {
    #[cfg(target_os = "linux")]
    if binding.unbind
        && let Some(cpuinfo) = &binding.cpuinfo_lock
    {
        cpuinfo.cpuinfo.unbind_bound_thr();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = binding;
}

/// Release the parent side of the fork's CPU topology read lock.
// Port of erts/emulator/beam/erl_cpu_topology.c:833-839 (erts_sched_bind_atfork_parent), OTP-29.1.1.
pub fn erts_sched_bind_atfork_parent(binding: AtForkBinding) {
    #[cfg(target_os = "linux")]
    drop(binding);
    #[cfg(not(target_os = "linux"))]
    let _ = binding;
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_init_check_cpu_bind), OTP-29.1.1.
pub(super) fn erts_sched_init_check_cpu_bind(esdp: &ErtsSchedulerData) {
    let data = crate::natives::erl_cpu_topology::read_topology();
    let reader_group = data.reader_groups_map.lookup(esdp.no(), esdp.cpu_id.get());
    let counter_group = data
        .decentralized_counter_groups_map
        .lookup(esdp.no(), esdp.cpu_id.get());
    drop(data);
    flxctr_groups_callback(esdp, counter_group);
    reader_groups_callback(esdp.no(), reader_group, false);
    sched_cpu_bind_main_status(esdp.no(), true);
}

/// `max_main_threads`: normal schedulers numbered up to it are ethr main threads while they
/// are not suspended.
// Port of erts/emulator/beam/erl_cpu_topology.c:63 (max_main_threads), OTP-29.1.1.
pub(super) static MAX_MAIN_THREADS: AtomicUsize = AtomicUsize::new(0);

/// The main-thread tail of erl_cpu_topology.c's scheduler binding functions:
/// `if (esdp->no <= max_main_threads) erts_thr_set_main_status(on, on ? esdp->no : 0)`.
// Port of erts/emulator/beam/erl_cpu_topology.c:481-482
// (erts_sched_check_cpu_bind_prep_suspend), :491-492 (erts_sched_check_cpu_bind_post_suspend)
// and :597-598 (erts_sched_init_check_cpu_bind), OTP-29.1.1.
pub(super) fn sched_cpu_bind_main_status(no: usize, on: bool) {
    if no <= MAX_MAIN_THREADS.load(Ordering::Relaxed) {
        raw::erts_thr_set_main_status(on, no);
    }
}

/// The `ERTS_RUNQ_FLG_CHK_CPU_BIND` test of `continue_check_activities_to_run`: clears the flag
/// and runs [`erts_sched_check_cpu_bind`] when it is set.
// Port of erts/emulator/beam/erl_process.c:9841-9854 (continue_check_activities_to_run),
// OTP-29.1.1.
#[inline(always)]
pub(super) fn erts_sched_chk_cpu_bind_flag(
    esdp: &ErtsSchedulerData,
    rq: &mut run_queue::RqHold<'_>,
) {
    let flags = &esdp.runq().flags;
    if flags.load(Ordering::Acquire) & balance::FLG_CHK_CPU_BIND != 0 {
        flags.fetch_and(!balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
        rq.unlock();
        erts_sched_check_cpu_bind(esdp, false);
        rq.lock();
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (reader_groups_callback), OTP-29.1.1.
fn reader_groups_callback(no: usize, group: Option<usize>, suspending: bool) {
    if let Some(group) = group
        && no <= MAX_MAIN_THREADS.load(Ordering::Relaxed)
    {
        raw::erts_rwmtx_set_reader_group(if suspending { 0 } else { group + 1 });
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (flxctr_groups_callback) and
// erl_flxctr.c (erts_flxctr_set_slot), OTP-29.1.1.
fn flxctr_groups_callback(esdp: &ErtsSchedulerData, group: Option<usize>) {
    esdp.flxctr_slot_no
        .set(group.map_or(0, |group| group as u32 + 1));
}

/// `erts_sched_check_cpu_bind_post_suspend(esdp)`: a resumed scheduler looks at its binding
/// on its next pass.
// Port of erts/emulator/beam/erl_cpu_topology.c:487 (erts_sched_check_cpu_bind_post_suspend:
// ERTS_RUNQ_FLGS_SET(esdp->run_queue, ERTS_RUNQ_FLG_CHK_CPU_BIND)), OTP-29.1.1.
pub(super) fn erts_sched_check_cpu_bind_post_suspend(esdp: &ErtsSchedulerData) {
    sched_cpu_bind_main_status(esdp.no, true);
    esdp.runq()
        .flags
        .fetch_or(balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
}

/// `erts_sched_check_cpu_bind(esdp)`: binds the scheduler thread to the CPU its run queue's
/// bind target names (or unbinds it), `esdp->cpu_id` recording the binding applied.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_sched_check_cpu_bind), OTP-29.1.1.
// `prep_suspend` is erl_cpu_topology.c:444 (erts_sched_check_cpu_bind_prep_suspend): a
// scheduler that suspends unbinds from its CPU.
pub(super) fn erts_sched_check_cpu_bind(esdp: &ErtsSchedulerData, prep_suspend: bool) {
    let mut data = crate::natives::erl_cpu_topology::write_topology();
    apply_cpu_binding(esdp, &mut data, prep_suspend);
    let logical = esdp.cpu_id.get();
    let reader_group = data.reader_groups_map.lookup(esdp.no(), logical);
    let counter_group = data
        .decentralized_counter_groups_map
        .lookup(esdp.no(), logical);
    drop(data);
    flxctr_groups_callback(esdp, if prep_suspend { None } else { counter_group });
    reader_groups_callback(esdp.no(), reader_group, prep_suspend);
}

/// The bind/unbind half of `erts_sched_check_cpu_bind`, under the write lock of
/// `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c
// (erts_sched_check_cpu_bind, erts_sched_check_cpu_bind_prep_suspend), OTP-29.1.1.
fn apply_cpu_binding(
    esdp: &ErtsSchedulerData,
    data: &mut crate::natives::erl_cpu_topology::CpuTopologyData,
    prep_suspend: bool,
) {
    let relation = &mut data.scheduler2cpu_map[esdp.no() - 1];
    // Beyond erts: this always succeeds, so that no scheduler keeps the id of a CPU it is not
    // bound to.
    let mut unbind_bound = || {
        let res = data.cpuinfo.unbind_bound_thr();
        data.recheck_binding |= res == Unbind::Released;
        match res {
            Unbind::Done | Unbind::Released => 0,
            Unbind::Failed(res) => res,
        }
    };
    if prep_suspend {
        if relation.bound_id >= 0 && unbind_bound() == 0 {
            esdp.cpu_id.set(-1);
            relation.bound_id = -1;
        }
        return;
    }

    let cpu_id = relation.bind_id;
    let mut unbind = cpu_id < 0;
    if cpu_id >= 0 && cpu_id != relation.bound_id {
        let res = data.cpuinfo.erts_bind_to_cpu(cpu_id);
        if res == 0 {
            esdp.cpu_id.set(cpu_id);
            relation.bound_id = cpu_id;
        } else {
            crate::utils::erts_send_error_to_logger_nogl(&format!(
                "Scheduler {} failed to bind to cpu {cpu_id}: {}\n",
                esdp.no(),
                arinsal_drv::errno_id(-res)
            ));
            unbind = relation.bound_id >= 0;
        }
    }
    if unbind {
        // Get rid of old binding.
        let res = if relation.bound_id >= 0 {
            unbind_bound()
        } else {
            data.cpuinfo.erts_unbind_from_cpu()
        };
        if res == 0 {
            esdp.cpu_id.set(-1);
            relation.bound_id = -1;
        } else if res != -libc::ENOTSUP {
            crate::utils::erts_send_error_to_logger_nogl(&format!(
                "Scheduler {} failed to unbind from cpu {cpu_id}: {}\n",
                esdp.no(),
                arinsal_drv::errno_id(-res)
            ));
        }
    }
}

impl Scheduler {
    /// Flags every normal run queue to re-check its CPU binding and wakes its scheduler.
    // Port of erts/emulator/beam/erl_process.c:3932 (erts_sched_notify_check_cpu_bind),
    // OTP-29.1.1.
    pub(crate) fn erts_sched_notify_check_cpu_bind(&self) {
        for worker in 0..self.worker_count() {
            runq(worker)
                .flags
                .fetch_or(balance::FLG_CHK_CPU_BIND, Ordering::AcqRel);
            runq(worker).wake_scheduler();
        }
    }
}
