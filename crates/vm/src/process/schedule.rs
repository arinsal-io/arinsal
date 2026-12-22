// Port of erts/emulator/beam/erl_process.c (erts_schedule), OTP-29.1.1.

use super::*;

impl Process {
    /// `offsetof(Process, common.id)`: the tagged pid word the process table writes once
    /// before the process is published (erl_ptab.h `ErtsPTabElementCommon.id`).
    pub(crate) const COMMON_ID_OFFSET: usize =
        std::mem::offset_of!(Process, heap) + arinsal_term::ProcessHeap::COMMON_ID_OFFSET;

    /// `offsetof(Process, flags)`.
    // Port of erts/emulator/beam/erl_process.h (`Process.flags`), OTP-29.1.1.
    pub(crate) const P_FLAGS_OFFSET: usize = std::mem::offset_of!(Process, heap)
        + std::mem::offset_of!(arinsal_term::ProcessHeap, abi)
        + std::mem::offset_of!(arinsal_term::NativeAbi, flags);

    /// `offsetof(Process, current)`.
    // Port of erts/emulator/beam/erl_process.h (`const ErtsCodeMFA *current`), OTP-29.1.1.
    pub(crate) const CURRENT_OFFSET: usize = std::mem::offset_of!(Process, heap)
        + std::mem::offset_of!(arinsal_term::ProcessHeap, abi)
        + std::mem::offset_of!(arinsal_term::NativeAbi, current);

    /// `offsetof(Process, i)`.
    // Port of erts/emulator/beam/erl_process.h (`ErtsCodePtr i`), OTP-29.1.1.
    pub(crate) const CODE_I_OFFSET: usize = std::mem::offset_of!(Process, heap)
        + std::mem::offset_of!(arinsal_term::ProcessHeap, abi)
        + std::mem::offset_of!(arinsal_term::NativeAbi, i);

    /// The `c_p` prefix of the process struct.
    pub(crate) fn native_abi_mut(&mut self) -> &mut arinsal_term::NativeAbi {
        &mut self.heap.abi
    }

    // Port of erts/emulator/beam/erl_process.c:12723-12727 (erl_create_process), OTP-29.1.1.
    // `p->common.id` is already written by the process table (erts_ptab_new_element).
    pub(crate) fn init_in_place(&mut self) {
        self.bind_erts_prefix();
        self.msgq().init_in_place();
        self.sig_cont_mut().init_in_place();
    }
}

/// `copy_in_registers(c_p, reg)`: load the saved argument registers into this scheduler's
/// register array before the slice runs.
// Port of erts/emulator/beam/beam_common.c:336 (copy_in_registers) and
// jit/arm/process_main.cpp:226, OTP-29.1.1.
pub(crate) fn copy_in_registers(c_p: &mut CP<'_>, reg: &SchedulerData) {
    reg.registers.with(|reg| {
        crate::raw::beam_common_ffi::copy_in_registers(
            c_p.as_ptr().cast(),
            reg.x_reg_array.as_mut_ptr().cast(),
        );
    });
}

/// `copy_out_registers(c_p, reg)`: save the live registers out of a dirty scheduler's
/// register array when its dirty call switches out.
// Port of erts/emulator/beam/beam_common.c:306 (copy_out_registers) and
// jit/arm/process_main.cpp:157, OTP-29.1.1.
pub(crate) fn copy_out_registers(c_p: &mut CP<'_>, reg: &SchedulerData) {
    reg.registers.with(|reg| {
        crate::raw::beam_common_ffi::copy_out_registers(
            c_p.as_ptr().cast(),
            reg.x_reg_array.as_mut_ptr().cast(),
        );
    });
}

// Port of erts/emulator/beam/erl_process.c:10293-10470 (erts_schedule, schedule-in of the
// selected process: `p->fcalls = reds`, the
// RUNNING_SYS work, then `return p` to process_main or `goto sched_out_proc`), OTP-29.1.1.
// One body in the erts order; the steps it shares with no other path are inline.
pub(crate) fn schedule_in(
    c_p: &mut CP<'_>,
    esdp: &ErtsSchedulerData,
    mut state: arinsal_term::PsFlg,
    reds: u32,
    calls: &mut u32,
) -> bool {
    use crate::psflg;

    // `c_p` (the native prefix at the start of this task) and the process state word are in
    // one process struct, the state word at `offsetof(Process, state)` from `c_p`.
    debug_assert_eq!(
        std::ptr::from_ref(c_p.state()).addr() - c_p.as_ptr().addr(),
        crate::process::PROCESS_STATE_OFFSET
    );
    let dirty = esdp.scheduler_type().is_dirty();
    // Port of erts/emulator/beam/erl_process.c:10183 and 10435, OTP-29.1.1:
    // schedule-in charges local reds until a slice is ready to enter process_main.
    let context_reds = reds as i32;
    let mut reds = context_reds;
    // Port of erts/emulator/beam/erl_process.c:10295-10427 (erts_schedule), OTP-29.1.1:
    // wait for a dirty signal handler that is handling this process's signals, then on a
    // normal scheduler the RUNNING_SYS work and the GC check, for every process it selects,
    // an exiting one included (signal handling returns at once for it; its sys tasks and GC
    // are skipped). A dirty scheduler touches the signal queue only in
    // ERTS_PSFLG_DIRTY_RUNNING_SYS; its job runs in erts_dirty_process_main.
    if dirty {
        std::hint::cold_path();
        if state.intersects(psflg::DIRTY_RUNNING_SYS) {
            state = crate::erl_proc_sig_queue::erts_proc_sig_check_wait_dirty_handle_signals(
                c_p, esdp, state,
            );
            // `goto sched_out_proc`.
            if state.intersects(psflg::EXITING) {
                return false;
            }
        }
    } else {
        state = crate::erl_proc_sig_queue::erts_proc_sig_check_wait_dirty_handle_signals(
            c_p, esdp, state,
        );
        if !super::executor_run::schedule_in_running_sys(c_p, esdp, &mut state, &mut reds) {
            *calls = (context_reds - reds) as u32;
            return false;
        }
    }
    use crate::proc_create::raw;
    raw::set_fcalls(c_p, reds);
    // Charge schedule-in work before installing the expired receive continuation,
    // while MAIN is still held (erl_process.c:10435-10459).
    if reds != context_reds {
        let actual = (context_reds - reds) as u32 - esdp.take_virtual_reds();
        raw::add_reds(c_p, u64::from(actual));
        esdp.erts_proc_reductions_executed(psflg::usr_prio(state) as usize, reds as u32, actual);
    }
    raw::receive_timeout_schedule_in(c_p, state);
    true
}

// Port of erts/emulator/beam/erl_process.c (sched_thread_func: `process_main(esdp)`) and
// jit/x86/process_main.cpp and jit/arm/process_main.cpp (emit_process_main), OTP-29.1.1.
pub(crate) fn process_main(esdp: &ErtsSchedulerData) -> ! {
    crate::erts_sched_registers(esdp).registers.process_main()
}

/// The register file of a dirty scheduler and its shadow process.
// Port of erts/emulator/beam/erl_process.c:6030-6032 (init_scheduler_data:
// init_scheduler_registers allocates a dirty scheduler's register file, then
// `esdp->dirty_shadow_process = shadow_proc`), OTP-29.1.1.
pub(crate) fn dirty_scheduler_data() -> SchedulerData {
    let esdp = SchedulerData::dirty();
    esdp.dirty_shadow_process
        .set(Some(crate::erl_nfunc_sched::erts_init_dirty_shadow_proc()));
    esdp
}

impl Process {
    /// `erts_proc_sched_data(c_p)->virtual_reds`: what the running slice gave up without it
    /// being the process's own work.
    // Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data) and :707
    // (`virtual_reds`), OTP-29.1.1.
    #[inline]
    pub(crate) fn sched_virtual_reds(&self) -> u32 {
        crate::erts_proc_sched_data_ref(self, |esdp| esdp.virtual_reds())
            .expect("erts_proc_sched_data: called on a scheduler thread")
    }

    /// `erts_proc_sched_data(c_p)->virtual_reds += reds`.
    // Port of erts/emulator/beam/bif.h:85-112 (ERTS_VBUMP_*), OTP-29.1.1.
    #[inline]
    pub(crate) fn add_sched_virtual_reds(&self, reds: u32) {
        crate::erts_proc_sched_data_ref(self, |esdp| esdp.add_virtual_reds(reds))
            .expect("erts_proc_sched_data: called on a scheduler thread")
    }
}

// Port of erts/emulator/beam/erl_process.c:10508 (trace_schedule_in), OTP-29.1.1.
#[cold]
pub(crate) fn trace_schedule_in(c_p: &CP<'_>, state: arinsal_term::PsFlg) {
    let delay = crate::erts_thr_progress_unmanaged_delay();
    let (flags, name) =
        if state.intersects(crate::psflg::EXITING) && !c_p.process().termination_data().is_null() {
            (crate::trace::EXITING, arinsal_term::atoms::IN_EXITING)
        } else {
            (crate::trace::SCHED_PROCS, arinsal_term::atoms::IN)
        };
    crate::trace::trace_sched_in(c_p.proc_ptr(), flags, name);
    if crate::trace::is_traced_word(c_p.process().erts_trace_flags(), crate::trace::CALL) {
        crate::proc_create::raw::schedule_time_break(
            c_p,
            crate::trace_bp::ERTS_BP_CALL_TIME_SCHEDULE_IN,
        );
    }
    delay.continue_();
}

// Port of erts/emulator/beam/erl_process.c:10550 (trace_schedule_out), OTP-29.1.1.
#[cold]
pub(crate) fn trace_schedule_out(c_p: &CP<'_>, state: arinsal_term::PsFlg, flags: u32) {
    let delay = crate::erts_thr_progress_unmanaged_delay();
    if crate::trace::is_traced_word(flags, crate::trace::CALL)
        && !state.intersects(crate::psflg::FREE)
    {
        crate::proc_create::raw::schedule_time_break(
            c_p,
            crate::trace_bp::ERTS_BP_CALL_TIME_SCHEDULE_OUT,
        );
    }
    let (class, name) =
        if state.intersects(crate::psflg::EXITING) && !c_p.process().termination_data().is_null() {
            (crate::trace::EXITING, arinsal_term::atoms::OUT_EXITING)
        } else {
            (crate::trace::SCHED_PROCS, arinsal_term::atoms::OUT)
        };
    if crate::trace::is_traced_word(flags, class) {
        crate::trace::trace_sched(c_p.proc_ptr(), class, name);
    }
    delay.continue_();
}

impl crate::CP<'_> {
    /// erl_create_process: `p->group_leader` (an inherited leader is already installed in
    /// the new heap; otherwise the process leads its own group), before it is published.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
    pub(crate) fn erl_create_process_group_leader(&mut self) {
        if self.heap().abi.group_leader == Term::NIL {
            let pid = self.process().self_pid().expect("assigned process pid");
            self.heap_mut().abi.group_leader = pid.into();
        }
    }
}
