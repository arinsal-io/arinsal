// Port of erts/emulator/beam/erl_process.c (erts_schedule), OTP-29.1.1.

use super::*;

impl Task for Process {
    type Message = Message;
    type SchedulerData = SchedulerData;
    const COMMON_ID_OFFSET: usize =
        std::mem::offset_of!(Process, heap) + arinsal_term::ProcessHeap::COMMON_ID_OFFSET;

    fn common_id_mut(&mut self) -> &mut u64 {
        &mut self.heap.abi.self_pid
    }

    const STATE_IN_PREFIX: bool = true;
    const STATE_WORD_OFFSET: usize = arinsal_term::ProcessHeap::STATE_OFFSET;

    fn set_signal_probe(&mut self, probe: arinsal_sched::SignalProbe<crate::process::Message>) {
        crate::Process::set_signal_probe(self, Some(probe));
    }

    // Port of erts/emulator/beam/erl_process.h (`erts_atomic_t psd`), OTP-29.1.1.
    const PSD_OFFSET: Option<usize> = Some(std::mem::offset_of!(Process, psd));

    fn suspend_internal(&mut self) {
        crate::suspend::suspend_self(self);
    }

    fn resume_internal_suspend(&mut self) -> bool {
        crate::suspend::resume_self(self)
    }
    // Port of erts/emulator/beam/erl_process.c (schedule: process scheduling statistics), OTP-29.1.1.

    fn scheduler_data(&self) -> Option<&arinsal_sched::ProcSchedData<Self>> {
        Some(&self.scheduler_data)
    }

    // Port of erts/emulator/beam/erl_process.c:12723-12727 (erl_create_process), OTP-29.1.1.
    // `p->common.id` is already written by the process table (erts_ptab_new_element).
    fn init_in_place(&mut self, _pid: Pid) {
        self.bind_erts_prefix();
        self.inbox.init_in_place();
        self.sig_cont_mut().init_in_place();
    }

    // Port of erts/emulator/beam/jit/arm/process_main.cpp:226, OTP-29.1.1.
    fn copy_in_registers(c_p: &mut CP<'_>, reg: &SchedulerData) {
        reg.registers.with(|reg| {
            crate::raw::beam_common_ffi::copy_in_registers(
                c_p.as_ptr().cast(),
                reg.x_reg_array.as_mut_ptr().cast(),
            );
        });
    }

    // Port of erts/emulator/beam/jit/arm/process_main.cpp:157, OTP-29.1.1.
    fn copy_out_registers(c_p: &mut CP<'_>, reg: &SchedulerData) {
        reg.registers.with(|reg| {
            crate::raw::beam_common_ffi::copy_out_registers(
                c_p.as_ptr().cast(),
                reg.x_reg_array.as_mut_ptr().cast(),
            );
        });
    }

    fn gc_nanoseconds(&self) -> u64 {
        self.stats.gc.nanoseconds
    }

    #[inline(always)]
    fn p_flags(&self) -> u32 {
        self.heap.abi.flags
    }

    // Port of erts/emulator/beam/erl_process.c:10195-10204 (erts_schedule), OTP-29.1.1.
    fn schedule_in_long_msgq(c_p: &mut CP<'_>) {
        crate::proc_create::raw::schedule_in_long_msgq(c_p);
    }

    // Port of erts/emulator/beam/erl_process.c:10287-10293 (erts_schedule), OTP-29.1.1.
    fn trace_schedule_in(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData, state: u32) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            let exiting = state & arinsal_sched::psflg::EXITING != 0;
            let trace_flags = ctx.erts_trace_flags();
            if trace_flags != 0 || exiting {
                trace_schedule_in_procs(c_p, ctx, trace_flags, exiting);
            }
        });
    }

    // Port of erts/emulator/beam/erl_process.c:10293-10470 (erts_schedule, schedule-in of the
    // selected process: `p->fcalls = reds`, the
    // RUNNING_SYS work, then `return p` to process_main or `goto sched_out_proc`), OTP-29.1.1.
    // One body in the erts order; the steps it shares with no other path are inline.
    fn schedule_in(
        c_p: &mut CP<'_>,
        esdp: &ErtsSchedulerData,
        state: u32,
        reds: u32,
        calls: &mut u32,
    ) -> bool {
        use arinsal_sched::psflg;

        esdp.with_ctx(c_p, |c_p, ctx| {
            // `c_p` (the native prefix at the start of this task) and the process state word are in
            // one process struct, the state word at `offsetof(Process, state)` from `c_p`.
            debug_assert_eq!(
                std::ptr::from_ref(ctx.proc_state()).addr() - c_p.as_ptr().addr(),
                crate::process::PROCESS_STATE_OFFSET
            );
            let exiting = state & (psflg::EXITING | psflg::FREE) != 0;
            let dirty = ctx.scheduler_type().is_dirty();
            crate::proc_create::raw::receive_timeout_schedule_in(c_p);
            // Port of erts/emulator/beam/erl_process.c:10183 and 10435, OTP-29.1.1:
            // schedule-in charges local reds until a slice is ready to enter process_main.
            let context_reds = reds as i32;
            let mut reds = context_reds;
            // Port of erts/emulator/beam/erl_process.c:10232-10318 (erts_schedule: the
            // RUNNING_SYS work is the normal-scheduler branch; erts_dirty_process_main runs
            // a dirty scheduler's job), OTP-29.1.1. A process that is exiting resumes its
            // exit (`p->i = beam_continue_exit`) without it.
            if dirty || exiting {
                // An exiting process claimed for system work (ERTS_PSFLG_RUNNING_SYS) goes to
                // ERTS_PSFLG_RUNNING: the cmpxchg of erl_process.c:10377-10404 never refuses an
                // exiting process.
                if !dirty && state & psflg::RUNNING_SYS != 0 {
                    let _ = ctx.running_sys_to_running();
                }
            } else {
                let execute =
                    super::executor_run::schedule_in_running_sys(c_p, ctx, state, &mut reds);
                *calls = (context_reds - reds) as u32;
                if !execute {
                    return false;
                }
            }
            crate::proc_create::raw::set_fcalls(c_p, reds);
            // Port of erts/emulator/beam/erl_process.c:10440-10470 (erts_schedule: `return p` to
            // process_main) and jit/x86/process_main.cpp:265-312 (`jmp c_p->i`), OTP-29.1.1:
            // the generated process_main jumps to `c_p->i` next, so the resume is set up here;
            // on a dirty scheduler `Task::run` runs the job.
            if !dirty {
                arinsal_sched::erts_sched_registers(esdp)
                    .registers
                    .with(|reg| super::executor_run::schedule_in_native(c_p, ctx, reg));
            }
            true
        })
    }

    // Port of erts/emulator/beam/beam_common.c:206-208 (erts_dirty_process_main),
    // OTP-29.1.1. Native calls are dispatched by take_dirty_job.
    #[inline(always)]
    fn run(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData, _budget: u32, _calls: &mut u32) {
        esdp.with_ctx(c_p, super::executor_run::erts_execute_dirty_system_task)
    }

    // Port of erts/emulator/beam/erl_process.c (sched_thread_func: `process_main(esdp)`) and
    // jit/x86/process_main.cpp and jit/arm/process_main.cpp (emit_process_main), OTP-29.1.1.
    fn process_main(esdp: &ErtsSchedulerData) -> ! {
        arinsal_sched::erts_sched_registers(esdp)
            .registers
            .process_main()
    }

    // Port of erts/emulator/beam/erl_process.c:9700 (erts_schedule: `p->reds +=
    // actual_reds`), OTP-29.1.1.
    #[inline]
    fn add_reds(c_p: &mut CP<'_>, actual_reds: u64) {
        crate::proc_create::raw::add_reds(c_p, actual_reds);
    }

    // Port of erts/emulator/beam/erl_process.c:9715-9718 (erts_schedule: `if
    // (ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS | F_TRACE_SCHED_EXIT | F_TRACE_SCHED |
    // F_TRACE_SCHED_PROCS)) trace_schedule_out(p, state)`), OTP-29.1.1: a process that
    // finished its exit is freed (ERTS_PSFLG_FREE) and has reported `out_exited` itself.
    fn trace_schedule_out(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData) {
        esdp.with_ctx(c_p, |c_p, ctx| {
            // `ERTS_TRACE_FLAGS(p)` is read once, from the process struct.
            let trace_flags = ctx.erts_trace_flags();
            let exiting = crate::proc_create::raw::has_exit_cont(c_p);
            if trace_flags != 0 || exiting {
                trace_schedule_out_procs(c_p, ctx, trace_flags, exiting);
            }
        })
    }

    fn trace_flush_task(pid: Pid) -> Option<crate::signals::Pending> {
        Some(crate::signals::Pending::flush_trace_messages(pid))
    }

    // Port of erts/emulator/beam/erl_trace.c (erts_system_profile_flags.runnable_procs), OTP-29.1.1.
    fn runnable_procs_profiled() -> bool {
        crate::natives::misc::profile_runnable_procs()
    }

    // Port of erts/emulator/beam/erl_process.h (`p->current`, `p->i`), OTP-29.1.1.
    const CURRENT_OFFSET: Option<usize> = Some(
        std::mem::offset_of!(Process, heap)
            + std::mem::offset_of!(arinsal_term::ProcessHeap, abi)
            + std::mem::offset_of!(arinsal_term::NativeAbi, current),
    );
    const CODE_I_OFFSET: Option<usize> = Some(
        std::mem::offset_of!(Process, heap)
            + std::mem::offset_of!(arinsal_term::ProcessHeap, abi)
            + std::mem::offset_of!(arinsal_term::NativeAbi, i),
    );

    fn profile_runnable_proc(
        id: Pid,
        exiting: bool,
        current: usize,
        i: usize,
        active: bool,
        delay: arinsal_sched::UnmanagedDelay<'_>,
    ) {
        crate::natives::misc::profile_runnable_proc(id, exiting, current, i, active, delay);
    }

    fn scheduler_shutdown(&mut self) {
        // The probe holds a reference to this process's own struct.
        self.set_signal_probe(None);
        if let Some(pid) = self.self_pid() {
            self.persistent_terms()
                .release_update_permission(crate::natives::sys::persistent_owner(pid));
        }
    }

    fn scheduler_profile_event(scheduler_id: u32, active: bool, active_schedulers: u32) {
        crate::natives::misc::profile_scheduler_event(scheduler_id, active, active_schedulers)
    }

    // Port of erts/emulator/beam/register.c (erts_whereis_name_to_id with a NULL c_p),
    // OTP-29.1.1.
    fn erts_whereis_name_to_id(name: arinsal_term::Atom) -> Option<arinsal_sched::Pid> {
        crate::erl_init::erts_runtime()?.reg.whereis_proc(name)
    }

    fn erts_check_async_ready(sched_id: usize) -> bool {
        arinsal_drv::erts_check_async_ready(sched_id)
    }

    fn erts_async_ready_clean(sched_id: usize) -> arinsal_sched::AsyncReadyClean {
        arinsal_drv::erts_async_ready_clean(sched_id)
    }

    fn erts_handle_yielded_ets_all_request(esdp: &arinsal_sched::ErtsSchedulerData<Self>) -> bool {
        crate::natives::erl_db::erts_handle_yielded_ets_all_request(esdp)
    }

    fn erts_ets_table_count(data: &SchedulerData) -> usize {
        data.ets_tables.table_count()
    }

    fn erts_db_shutdown(esdp: &arinsal_sched::ErtsSchedulerData<Self>) {
        crate::natives::erl_db::erts_db_shutdown(esdp);
    }

    fn erts_do_break_handling() {
        crate::natives::tty::erts_do_break_handling()
    }

    fn take_dirty_job(
        c_p: &mut CP<'_>,
        kind: arinsal_sched::DirtyKind,
        esdp: &SchedulerData,
    ) -> arinsal_sched::DirtyJob {
        let state = c_p.state();
        Process::take_dirty_job(c_p.task(), state, kind, esdp)
    }

    fn finish_dirty_job(&mut self, result: Box<dyn std::any::Any>, esdp: &SchedulerData) {
        Process::finish_dirty_job(self, result, esdp);
    }

    // Port of erts/emulator/beam/beam_common.c:176 (erts_dirty_process_main), OTP-29.1.1.
    fn erts_proc_sig_handle_pending_suspend(&mut self) {
        Process::erts_proc_sig_handle_pending_suspend(self);
    }

    // Port of erts/emulator/beam/erl_process.c:6030-6032 (init_scheduler_data:
    // init_scheduler_registers allocates a dirty scheduler's register file, then
    // `esdp->dirty_shadow_process = shadow_proc`), OTP-29.1.1.
    fn dirty_scheduler_data() -> SchedulerData {
        let esdp = SchedulerData::dirty();
        esdp.dirty_shadow_process
            .set(Some(crate::erl_nfunc_sched::erts_init_dirty_shadow_proc(
                crate::erl_init::erts_runtime()
                    .expect("erl_init builds the runtime before init_scheduler_data"),
            )));
        esdp
    }

    // Port of erts/emulator/beam/erl_process.c (delete_process), OTP-29.1.1: the heap,
    // off-heap list, message queue, dictionary and the link and monitor state are freed by
    // the exiting scheduler, not when the last reference to the struct goes.
    fn delete_process(&mut self) {
        // erts_proc_sig_cleanup_queues frees pending messages before PSD and heap state.
        self.inbox = MessageQueue::default();
        self.sig_cont_mut().clear();
        // Port of erl_process.c:13415-13461 (delete_process): PSD data precedes off-heap and
        // heap cleanup; nfunc cleanup runs while its wrapper is still in the PSD.
        crate::trace::clear_save_calls(self);
        crate::erl_nfunc_sched::erts_destroy_nfunc(self);
        crate::proc_create::raw::destroy_psd(&mut self.psd);
        self.heap.clear_for_exit_with_messages(&mut self.inbox);
        // The probe keeps a reference to this process; holding it past exit leaks the struct.
        self.set_signal_probe(None);
        self.dictionary = None;
        // Port of erl_process.c:13475 (delete_process sets `p->fvalue = NIL`).
        self.heap.abi.exc.fvalue = arinsal_term::Term::NIL.tagged_word();
        self.set_exit_cont(None);
        self.seq_trace_token = None;
        self.persistent_get_all = None;
        self.dirty_sys_tasks = Vec::new();
        self.parent_external = None;
        self.timer_pause = None;
        // erts_unblock_release_literal_area is the last operation in delete_process.
        self.unblock_literal_release();
    }
}

impl Process {
    /// `erts_proc_sched_data(c_p)->virtual_reds`: what the running slice gave up without it
    /// being the process's own work.
    // Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data) and :707
    // (`virtual_reds`), OTP-29.1.1.
    #[inline]
    pub(crate) fn sched_virtual_reds(&self) -> u32 {
        arinsal_sched::erts_proc_sched_data_ref(self, |esdp| esdp.virtual_reds())
            .expect("erts_proc_sched_data: called on a scheduler thread")
    }

    /// `erts_proc_sched_data(c_p)->virtual_reds += reds`.
    // Port of erts/emulator/beam/bif.h:85-112 (ERTS_VBUMP_*), OTP-29.1.1.
    #[inline]
    pub(crate) fn add_sched_virtual_reds(&self, reds: u32) {
        arinsal_sched::erts_proc_sched_data_ref(self, |esdp| esdp.add_virtual_reds(reds))
            .expect("erts_proc_sched_data: called on a scheduler thread")
    }

    // Port of erts/emulator/beam/erl_process.c:10508-10546 (trace_schedule_in), OTP-29.1.1: an
    // exiting process that resumes its exit (`p->u.terminate` set) reports `in_exiting`,
    // any other `in`; a call-time traced process starts its schedule-in time break.
    // The caller tests the trace flags first (erl_process.c:10292: `if (ERTS_IS_P_TRACED_FL(p,
    // ...) || p->u.terminate)`).
    #[cold]
    #[inline(never)]
    fn trace_schedule_in(
        process: &mut Process,
        ctx: &mut RunCtx<'_, crate::Process>,
        exiting: bool,
    ) {
        {
            {
                let pid = ctx.pid();
                if exiting {
                    let zero = [Term::small(0).expect("small zero")];
                    crate::trace::emit(
                        Some(&mut Vm {}),
                        process,
                        ctx,
                        pid,
                        crate::trace::EXITING,
                        "in_exiting",
                        &zero,
                    );
                } else {
                    // The MFA tuple is built on the process heap, where erts' HAlloc never fails.
                    let running = crate::trace::running_mfa(process, pid).unwrap_or(None);
                    let running_fields = [running.unwrap_or(Term::small(0).expect("small zero"))];
                    crate::trace::emit(
                        Some(&mut Vm {}),
                        process,
                        ctx,
                        pid,
                        crate::trace::RUNNING,
                        "in",
                        &running_fields,
                    );
                }
            }
        }
    }

    // Port of erts/emulator/beam/erl_process.c:10548-10570 (trace_schedule_out), OTP-29.1.1: a
    // process that yields in its exit reports `out_exiting`, any other `out`. A process that
    // finished its exit is freed (ERTS_PSFLG_FREE in `p->state`) and has reported `out_exited`
    // itself.
    // The caller tests the trace flags first (erl_process.c:9715: `if (ERTS_IS_P_TRACED_FL(p,
    // ...))`).
    #[cold]
    #[inline(never)]
    fn trace_schedule_out(
        process: &mut Process,
        ctx: &mut RunCtx<'_, crate::Process>,
        exiting: bool,
    ) {
        {
            {
                let pid = ctx.pid();
                if exiting {
                    let zero = [Term::small(0).expect("small zero")];
                    crate::trace::emit(
                        Some(&mut Vm {}),
                        process,
                        ctx,
                        pid,
                        crate::trace::EXITING,
                        "out_exiting",
                        &zero,
                    );
                } else {
                    // erl_trace.c:752-760 (trace_sched_session): no current function is reported
                    // as 0.
                    let running = crate::trace::running_mfa(process, pid).unwrap_or(None);
                    let running_fields = [running.unwrap_or(Term::small(0).expect("small zero"))];
                    crate::trace::emit(
                        Some(&mut Vm {}),
                        process,
                        ctx,
                        pid,
                        crate::trace::RUNNING,
                        "out",
                        &running_fields,
                    );
                }
            }
        }
    }

    /// Terminates the process with the exception `error` found no catch for: `{Value,
    /// Stacktrace}` for an error (add_stacktrace), the EXF_LOG message, then
    /// `erts_do_exit_process`.
    // Port of erts/emulator/beam/beam_common.c:685-725 (terminate_proc), OTP-29.1.1.
    pub(crate) fn terminate_proc(&mut self, ctx: &mut RunCtx<'_, crate::Process>, error: VmError) {
        let reason = exit_reason_from(self, &error);
        if matches!(&error, VmError::Raised(raised) if raised.class == arinsal_term::exc::Class::Error)
        {
            report_process_error(self, ctx, reason);
        }
        crate::signals::process_exiting(self);
        if trace_boot_enabled() {
            eprintln!("arinsal boot: process {:?} exited: {error}", ctx.pid());
        }
        // erl_process.c:14173 (erts_do_exit_process: `p->arity = 0`) runs inside.
        self.erts_do_exit_process(&mut Vm {}, ctx, reason);
    }
}

/// The schedule-in trace events of a process whose `ERTS_TRACE_FLAGS(p)` is `trace_flags`
/// (nonzero) or that resumes its exit: `in`/`in_exiting` and the `running_procs` event.
// Port of erts/emulator/beam/erl_process.c:10292 (erts_schedule: `if (ERTS_IS_P_TRACED_FL(p,
// ...)) trace_schedule_in(p, state)`) and erl_trace.c:704-716 (trace_sched), OTP-29.1.1.
#[cold]
#[inline(never)]
fn trace_schedule_in_procs(
    c_p: &mut CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    trace_flags: u32,
    exiting: bool,
) {
    let event_flag = if exiting {
        crate::trace::EXITING
    } else {
        crate::trace::RUNNING
    };
    if crate::trace::is_traced_word(trace_flags, event_flag) {
        Process::trace_schedule_in(c_p.task(), ctx, exiting);
    }
    if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::CALL) {
        crate::proc_create::raw::schedule_time_break(c_p, ctx.pid(), false);
    }
    if trace_flags & crate::trace::F_SENSITIVE == 0
        && u64::from(trace_flags) & crate::trace::RUNNING_PROCS != 0
    {
        crate::trace::emit_process(
            c_p.task(),
            ctx.pid(),
            crate::trace::RUNNING_PROCS,
            "in",
            &[],
        );
    }
}

/// The schedule-out trace events of a process whose `ERTS_TRACE_FLAGS(p)` is `trace_flags`
/// (nonzero) or that yields in its exit: the `running_procs` event, then `out`/`out_exiting`
/// unless the process finished its exit (ERTS_PSFLG_FREE: it reported `out_exited` itself).
// Port of erts/emulator/beam/erl_process.c:9715-9718 (erts_schedule: `if
// (ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS | F_TRACE_SCHED_EXIT | F_TRACE_SCHED |
// F_TRACE_SCHED_PROCS)) trace_schedule_out(p, state)`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn trace_schedule_out_procs(
    c_p: &mut CP<'_>,
    ctx: &mut RunCtx<'_, crate::Process>,
    trace_flags: u32,
    exiting: bool,
) {
    if trace_flags & crate::trace::F_SENSITIVE == 0
        && u64::from(trace_flags) & crate::trace::RUNNING_PROCS != 0
    {
        crate::trace::emit_process(
            c_p.task(),
            ctx.pid(),
            crate::trace::RUNNING_PROCS,
            "out",
            &[],
        );
    }
    if ctx.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::FREE == 0 {
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::CALL) {
            crate::proc_create::raw::schedule_time_break(c_p, ctx.pid(), true);
        }
        let event_flag = if exiting {
            crate::trace::EXITING
        } else {
            crate::trace::RUNNING
        };
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), event_flag) {
            Process::trace_schedule_out(c_p.task(), ctx, exiting);
        }
    }
}
