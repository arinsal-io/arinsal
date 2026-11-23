use super::executor_run::process_main;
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

    fn state_word(&self) -> Option<&std::sync::atomic::AtomicU32> {
        Some(&self.heap.abi.state)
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
    }

    // A process without a runtime exits at once in `run_task` and never reaches Erlang code.
    fn copy_in_registers(c_p: &mut CP<'_>, reg: &SchedulerData) {
        let process = c_p.task();
        if process.runtime.is_some() {
            reg.registers
                .with(|reg| crate::beam_common::copy_in_registers(process, &mut reg.x_reg_array));
        }
    }

    fn copy_out_registers(c_p: &mut CP<'_>, reg: &SchedulerData) {
        let process = c_p.task();
        if process.runtime.is_some() {
            reg.registers
                .with(|reg| crate::beam_common::copy_out_registers(process, &reg.x_reg_array));
        }
    }

    fn gc_nanoseconds(&self) -> u64 {
        self.stats.gc.nanoseconds
    }

    #[inline(always)]
    fn p_flags(&self) -> u32 {
        self.heap.abi.flags
    }

    // Port of erts/emulator/beam/erl_process.c:10232-10470 (erts_schedule, schedule-in of the
    // selected process: `p->scheduler_data = esdp`, trace_schedule_in, `p->fcalls = reds`, the
    // RUNNING_SYS work, then `return p` to process_main or `goto sched_out_proc`), OTP-29.1.1.
    // One body in the erts order; the steps it shares with no other path are inline.
    fn schedule_in(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData, reds: u32, calls: &mut u32) -> bool {
        esdp.with_ctx(c_p, |process, ctx| {
            // `c_p` (the native prefix at the start of this task) and the process state word are in
            // one process struct, the state word at `offsetof(Process, state)` from `c_p`.
            debug_assert_eq!(
                std::ptr::from_ref(ctx.proc_state()).addr()
                    - std::ptr::from_mut(process.native_header()).addr(),
                crate::process::PROCESS_STATE_OFFSET
            );
            // The NIF hub of this scheduler reads `esdp->current_process`, which erts_schedule
            // set (erl_process.c:10180, OTP-29.1.1).
            crate::natives::nif::bind_scheduler_hub(process);
            // Port of erts/emulator/beam/erl_process.c:10232 (`p->scheduler_data = esdp`; the
            // scheduler number process_info reports is `esdp->no`), OTP-29.1.1.
            crate::proc_create::raw::erts_psd_set_word(
                &process.psd,
                crate::proc_create::raw::ERTS_PSD_SCHED_ID,
                ctx.scheduler_id().unwrap_or(0),
            );
            // `c_p->common` is already present when `erts_schedule` traces the first schedule-in.
            // Attach its direct view before trace emission, which reads trace flags and refs.
            if process.signal_probe().is_none()
                && let Some(probe) = ctx.signal_probe()
            {
                process.set_signal_probe(Some(probe));
            }
            // Port of erts/emulator/beam/erl_process.c:10292 (erts_schedule: `if
            // (ERTS_IS_P_TRACED_FL(p, F_TRACE_SCHED...) || exiting) trace_schedule_in(p,
            // state)`), OTP-29.1.1.
            // `ERTS_TRACE_FLAGS(p)` is read once, from the process struct.
            let exiting = process.has_exit_cont();
            let trace_flags = ctx.erts_trace_flags();
            if trace_flags != 0 || exiting {
                trace_schedule_in_procs(process, ctx, trace_flags, exiting);
            }
            if process.receive_timeout_pos.is_some() {
                process.receive_timeout_schedule_in();
            }
            // Port of erts/emulator/beam/erl_process.c:10435 (`p->fcalls = reds`), OTP-29.1.1:
            // the RUNNING_SYS work below charges `reds` (`reds -= sig_reds`, `reds -= cost`)
            // through `c_p->fcalls`.
            let reds = reds.min(i32::MAX as u32) as i32;
            process.heap.abi.fcalls = reds;
            // Port of erts/emulator/beam/erl_process.c:10232-10318 (erts_schedule: the
            // RUNNING_SYS work is the normal-scheduler branch; erts_dirty_process_main runs
            // a dirty scheduler's job), OTP-29.1.1. A process that is exiting resumes its
            // exit (`p->i = beam_continue_exit`) without it.
            let dirty = ctx.scheduler_type().is_dirty();
            if dirty || process.runtime.is_none() || process.dirty_exiting() || exiting {
                // An exiting process claimed for system work (ERTS_PSFLG_RUNNING_SYS) goes to
                // ERTS_PSFLG_RUNNING: the cmpxchg of erl_process.c:10377-10404 never refuses an
                // exiting process.
                if !dirty
                    && ctx.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::RUNNING_SYS
                        != 0
                {
                    let _ = ctx.running_sys_to_running();
                }
            } else {
                let result = super::executor_run::schedule_in_running_sys(process, ctx);
                let used = u32::try_from(reds.saturating_sub(process.heap.abi.fcalls)).unwrap_or(0);
                *calls = used;
                let outcome = match result {
                    // Port of erts/emulator/beam/erl_process.c:10436-10440 (`if (reds !=
                    // context_reds) { actual_reds = context_reds - reds -
                    // esdp->virtual_reds; ... p->reds += actual_reds; }`), OTP-29.1.1: the
                    // scheduler resets `esdp->virtual_reds` right after (schedule_in).
                    Ok(true) => {
                        let actual_reds = used.saturating_sub(esdp.virtual_reds());
                        process.add_reds(u64::from(actual_reds));
                        None
                    }
                    Ok(false) => Some(Ok(RunState::Yield)),
                    Err(error) => Some(Err(error)),
                };
                if let Some(outcome) = outcome {
                    // `goto sched_out_proc`: the schedule-in work is the slice's outcome.
                    process.finish_run(ctx, outcome);
                    return false;
                }
            }
            // Port of erts/emulator/beam/erl_process.c:10440-10470 (erts_schedule: `return p` to
            // process_main) and jit/x86/process_main.cpp:265-312 (`jmp c_p->i`), OTP-29.1.1: on
            // x86 the generated process_main jumps to `c_p->i` next, so the resume is set up
            // here; on a dirty scheduler, and on arm, `Task::run` runs the slice.
            #[cfg(target_arch = "x86_64")]
            if !dirty {
                if !process.schedule_in_admit(ctx) {
                    return false;
                }
                let data = arinsal_sched::erts_sched_registers(esdp);
                let slice = data
                    .registers
                    .with(|reg| super::executor_run::schedule_in_native(process, ctx, reg));
                data.slice.set(Some(slice));
            }
            true
        })
    }

    // Inlined into the worker loop: the slice between erts_schedule's schedule-in and
    // schedule-out, as process_main runs it.
    #[inline(always)]
    fn run(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData, _budget: u32, calls: &mut u32) {
        esdp.with_ctx(c_p, |process, ctx| {
            // Port of jit/arm/process_main.cpp (`REDS_IN = FCALLS` after copy_in_registers),
            // OTP-29.1.1: only process_main stores REDS_IN. erts_dirty_process_main
            // (beam_common.c:179-300) never does: its DIRTY_RUNNING_SYS task runs on the
            // switched-out process, whose saved `arg_reg` includes `def_arg_reg[5]`.
            if ctx.scheduler_type() == arinsal_sched::SchedulerType::Normal {
                process.x.set_reds_in(process.heap.abi.fcalls);
            }
            // Port of erts/emulator/beam/beam_common.c (erts_dirty_process_main: `start_time`),
            // OTP-29.1.1: a dirty CPU scheduler charges the time from picking the process up.
            let dirty_start = (ctx.scheduler_type() == arinsal_sched::SchedulerType::DirtyCpu)
                .then(std::time::Instant::now);
            process.run_task(ctx);
            *calls = process.reds_used(ctx, dirty_start);
        })
    }

    // Port of erts/emulator/beam/erl_process.c (sched_thread_func: `process_main(esdp)`) and
    // jit/x86/process_main.cpp (emit_process_main), OTP-29.1.1.
    #[cfg(target_arch = "x86_64")]
    fn process_main(esdp: &ErtsSchedulerData) -> ! {
        arinsal_sched::erts_sched_registers(esdp)
            .registers
            .process_main()
    }

    // Port of erts/emulator/beam/erl_process.c:9700 (erts_schedule: `p->reds +=
    // actual_reds`), OTP-29.1.1.
    #[inline]
    fn add_reds(&mut self, actual_reds: u64) {
        self.reductions_used = self.reductions_used.saturating_add(actual_reds);
    }

    // Port of erts/emulator/beam/erl_process.c:9715-9718 (erts_schedule: `if
    // (ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS | F_TRACE_SCHED_EXIT | F_TRACE_SCHED |
    // F_TRACE_SCHED_PROCS)) trace_schedule_out(p, state)`), OTP-29.1.1: a process that
    // finished its exit is freed (ERTS_PSFLG_FREE) and has reported `out_exited` itself.
    fn trace_schedule_out(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData) {
        esdp.with_ctx(c_p, |process, ctx| {
            // `ERTS_TRACE_FLAGS(p)` is read once, from the process struct.
            let trace_flags = ctx.erts_trace_flags();
            let exiting = process.has_exit_cont();
            if trace_flags != 0 || exiting {
                trace_schedule_out_procs(process, ctx, trace_flags, exiting);
            }
        })
    }

    // Port of erts/emulator/beam/erl_process.c:6809-6818 (schedule_out_process:
    // `profile_runnable_proc(p, am_inactive)`), OTP-29.1.1. `profile_active` pairs it with the
    // `active` the next schedule-in reports.
    fn profile_runnable_proc(c_p: &mut CP<'_>, esdp: &ErtsSchedulerData, active: bool) {
        if !crate::natives::misc::profile_runnable_procs() {
            return;
        }
        esdp.with_ctx(c_p, |process, ctx| {
            crate::natives::misc::profile_process_event(process, ctx, active);
            process.slice_mut().profile_active = active;
        })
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

    fn erts_check_async_ready(sched_id: usize) -> bool {
        arinsal_drv::erts_check_async_ready(sched_id)
    }

    fn erts_async_ready_clean(sched_id: usize) -> arinsal_sched::AsyncReadyClean {
        arinsal_drv::erts_async_ready_clean(sched_id)
    }

    fn erts_do_break_handling() {
        crate::natives::tty::erts_do_break_handling()
    }

    fn take_dirty_job(
        &mut self,
        kind: arinsal_sched::DirtyKind,
        esdp: &SchedulerData,
    ) -> Option<arinsal_sched::DirtyJob> {
        Process::take_dirty_job(self, kind, esdp)
    }

    fn finish_dirty_job(&mut self, result: Box<dyn std::any::Any>, esdp: &SchedulerData) {
        Process::finish_dirty_job(self, result, esdp);
    }

    // Port of erts/emulator/beam/erl_process.c:6030-6032 (init_scheduler_data:
    // init_scheduler_registers allocates a dirty scheduler's register file, then
    // `esdp->dirty_shadow_process = shadow_proc`), OTP-29.1.1.
    fn dirty_scheduler_data() -> SchedulerData {
        let esdp = SchedulerData::dirty();
        esdp.dirty_shadow_process
            .set(Some(crate::erl_nfunc_sched::erts_init_dirty_shadow_proc()));
        esdp
    }

    // Port of erts/emulator/beam/erl_process.c (delete_process), OTP-29.1.1: the heap,
    // off-heap list, message queue, dictionary and the link and monitor state are freed by
    // the exiting scheduler, not when the last reference to the struct goes.
    fn delete_process(&mut self) {
        // erts_proc_sig_cleanup_queues frees pending messages before PSD and heap state.
        self.inbox = MessageQueue::default();
        *self.sig_cont_mut() = Default::default();
        // Port of erl_process.c:13415-13461 (delete_process): PSD data precedes off-heap and
        // heap cleanup; nfunc cleanup runs while its wrapper is still in the PSD.
        crate::trace::clear_save_calls(self);
        crate::erl_nfunc_sched::erts_destroy_nfunc(self);
        crate::proc_create::raw::destroy_psd(&mut self.psd);
        self.heap.clear_for_exit();
        // The probe keeps a reference to this process; holding it past exit leaks the struct.
        self.set_signal_probe(None);
        self.dictionary = None;
        // Port of erl_process.c:13475 (delete_process sets `p->fvalue = NIL`).
        self.heap.abi.exc.fvalue = arinsal_term::Term::NIL.tagged_word();
        self.set_exit_cont(None);
        self.seq_trace_token = None;
        self.final_exit_reason = None;
        // erts_unblock_release_literal_area is the last operation in delete_process.
        self.unblock_literal_release();
        self.cold = None;
    }

    fn reap_signals(&mut self, pid: Pid, events: Vec<(Term, Event<Message>)>) {
        let mut monitors = Vec::new();
        let mut links = Vec::new();
        let mut unlink_acks = Vec::new();
        let mut literal_replies = Vec::new();
        for (event_from, event) in events {
            match event.payload {
                Payload::Signal(Signal::Monitor { half }) => {
                    monitors.push((half.view().reference(), sender_pid(event_from)));
                }
                Payload::Signal(Signal::MonitorOpaque { reference, shared }) => {
                    if shared
                        .0
                        .downcast_ref::<arinsal_nif::ResourceMonitor>()
                        .is_none()
                    {
                        monitors.push((reference, sender_pid(event_from)));
                    }
                }
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:7426 (erts_proc_exit_handle_signal),
                // OTP-29.1.1: a link that reaches a process after its exit handling gets `noproc`.
                Payload::Signal(Signal::Link) => links.push(sender_pid(event_from)),
                Payload::Signal(Signal::DistLink(shared)) => {
                    if let Some(link) = crate::dist::DistLinkHalf::take(&shared) {
                        crate::dist::proc_exit_handle_link(
                            self.runtime,
                            pid,
                            link,
                            Term::atom(arinsal_term::atoms::NOPROC),
                        );
                    }
                }
                Payload::Signal(Signal::DistUnlink(op)) => {
                    if let Some(runtime) = self.runtime {
                        crate::dist::reply_dist_unlink_ack(runtime, &op);
                    }
                }
                // A spawn reply that reached the queue after exit handling: answered as when
                // erts_proc_sig_send_dist_spawn_reply fails (dist.c:3090-3121).
                Payload::Signal(Signal::DistSpawnReply(shared)) => {
                    if let (Some(runtime), Some(data)) = (
                        self.runtime,
                        shared.0.downcast_ref::<crate::dist::DistSpawnReplyData>(),
                    ) {
                        crate::dist::spawn_reply_send_failed(runtime, data);
                    }
                }
                Payload::Signal(Signal::Unlink(id)) => {
                    links.retain(|from| *from != sender_pid(event_from));
                    unlink_acks.push((sender_pid(event_from), id));
                }
                Payload::Signal(
                    Signal::Demonitor(reference) | Signal::DistDemonitor(reference),
                ) => {
                    monitors.retain(|(id, _)| *id != reference);
                }
                Payload::Signal(Signal::DemonitorOrigin(origin)) => {
                    let reference = origin.view().reference();
                    monitors.retain(|(id, _)| *id != reference);
                }
                // Port of erts/emulator/beam/erl_proc_sig_queue.c:7426 (erts_proc_exit_handle_signal),
                // OTP-29.1.1: an exiting process still answers a queued literal-copy request.
                Payload::Signal(Signal::LiteralAreaCopy(copy)) => {
                    let arinsal_sched::LiteralAreaCopyRequest {
                        request, requester, ..
                    } = *copy;
                    if let Ok(reply) =
                        request.literal_copy_reply(Term::atom(arinsal_term::atoms::OK))
                    {
                        literal_replies.push((requester, reply));
                    }
                }
                _ => {}
            }
        }
        if monitors.is_empty()
            && literal_replies.is_empty()
            && links.is_empty()
            && unlink_acks.is_empty()
        {
            return;
        }
        let Ok(scheduler) = self
            .runtime
            .as_ref()
            .map(|runtime| runtime.scheduler())
            .transpose()
        else {
            return;
        };
        let Some(scheduler) = scheduler else {
            return;
        };
        for (requester, reply) in literal_replies {
            let _ = scheduler.send(pid, requester, reply);
        }
        for (requester, id) in unlink_acks {
            let _ = scheduler.signal(pid, requester, Signal::UnlinkAckSignal(id));
        }
        for linker in links {
            if let Ok(reason) = Message::copy_from(Term::atom(arinsal_term::atoms::NOPROC)) {
                // A link exit (erts_proc_exit_handle_link), so the linker drops its half.
                let _ = scheduler.signal(pid, linker, Signal::ExitLinked(Box::new(reason)));
            }
        }
        for (reference, watcher) in monitors {
            let reason = self
                .final_exit_reason
                .unwrap_or_else(|| Term::atom(arinsal_term::atoms::NOPROC));
            let Ok(reason) = Message::copy_from(reason) else {
                continue;
            };
            let _ = scheduler.signal(
                pid,
                watcher,
                Signal::MonitorDown {
                    reference,
                    reason: Box::new(reason),
                },
            );
        }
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

    /// The x86 generated process_main's `do_schedule` of the slice the process ran natively,
    /// before it calls erts_schedule: the native exit of the slice's last entry, with the
    /// outcome left in `p->state`, `c_p->i`, `c_p->arity` and `c_p->fcalls`.
    // Port of erts/emulator/beam/jit/x86/process_main.cpp (context_switch /
    // context_switch_simplified / do_schedule store `c_p->i`, `c_p->arity`, `c_p->fcalls`,
    // then `calls = REDS_IN - FCALLS`, `erts_schedule(NULL, c_p, calls)`), OTP-29.1.1.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn do_schedule(&mut self, ctx: &mut RunCtx<'_, crate::Process>) {
        let data = arinsal_sched::erts_sched_registers(ctx.esdp());
        let slice = data
            .slice
            .take()
            .expect("do_schedule: the process ran a native slice");
        let result = data
            .registers
            .with(|reg| super::executor_run::schedule_out_native(self, ctx, reg, slice));
        self.slice_out(ctx, result);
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
                if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::CALL) {
                    crate::trace_bp::schedule_time_break(process, pid, false);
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
                if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::CALL) {
                    crate::trace_bp::schedule_time_break(process, pid, true);
                }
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

    /// The reductions the slice used, the `calls` the scheduler passes to `erts_schedule`:
    /// what it took from FCALLS on a normal scheduler, a dirty scheduler's own rule otherwise.
    /// `esdp->virtual_reds` stays for erts_schedule's schedule-out to subtract.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp (context_switch: `reds_used =
    // REDS_IN - FCALLS`) and beam_common.c (erts_dirty_process_main: `reds_used`), OTP-29.1.1.
    #[inline(always)]
    fn reds_used(
        &self,
        ctx: &mut RunCtx<'_, crate::Process>,
        dirty_start: Option<std::time::Instant>,
    ) -> u32 {
        let virtual_reds = ctx.esdp().virtual_reds();
        match ctx.scheduler_type() {
            arinsal_sched::SchedulerType::Normal => {
                u32::try_from(self.x.reds_in().saturating_sub(self.heap.abi.fcalls)).unwrap_or(0)
            }
            arinsal_sched::SchedulerType::DirtyIo => virtual_reds.saturating_add(1),
            arinsal_sched::SchedulerType::DirtyCpu => {
                let treds =
                    dirty_start.map_or(0, |start| arinsal_sched::erts_time2reds(start.elapsed()));
                u32::try_from(treds.saturating_add(u64::from(virtual_reds)))
                    .unwrap_or(i32::MAX as u32)
                    .min(i32::MAX as u32)
            }
        }
    }

    #[inline(always)]
    fn run_task(&mut self, ctx: &mut RunCtx<'_, crate::Process>) {
        if !self.run_task_begin(ctx) {
            return;
        }
        let esdp = ctx.esdp();
        let data = arinsal_sched::erts_sched_registers(esdp);
        let result = data.registers.with(|reg| process_main(self, ctx, reg));
        self.slice_out(ctx, result)
    }

    /// The part of [`Self::run_task`] before the process_main loop: `false` when the slice
    /// ended without running Erlang code.
    fn run_task_begin(&mut self, ctx: &mut RunCtx<'_, crate::Process>) -> bool {
        if !self.schedule_in_admit(ctx) {
            return false;
        }
        if self.has_exit_cont() {
            // Port of erts/emulator/beam/erl_process.c:14819 (erts_continue_exit_process
            // yield: `p->i = beam_continue_exit`) and beam_emu.c / jit/x86/instr_common.cpp:295
            // (continue_exit: `erts_continue_exit_process(c_p); goto do_schedule`),
            // OTP-29.1.1: an exiting process resumes at its exit continuation.
            self.erts_continue_exit_process(&mut Vm {}, ctx);
            return false;
        }
        true
    }

    /// The schedule-in checks before a process runs: a process with no runtime (the
    /// in-process test harness) or one a dirty signal handler already exited is freed at
    /// once (`false`); runnable-proc profiling records the process active.
    fn schedule_in_admit(&mut self, ctx: &mut RunCtx<'_, crate::Process>) -> bool {
        if self.runtime.is_none() {
            // A process with no node runtime (the in-process test harness) has no code to
            // run; it ends at once.
            ctx.erts_proc_exit_free(self);
            return false;
        }
        // Profiling allocates no side record unless runnable-proc profiling is actually on.
        // Port of erts/emulator/beam/erl_process.c:6978-6992 (schedule_process_sys_task and
        // the enqueue paths test erts_system_profile_flags.runnable_procs before
        // profile_runnable_proc), OTP-29.1.1: without profiling this is one flag test.
        if crate::natives::misc::profile_runnable_procs()
            && !self.slice().is_some_and(|work| work.profile_active)
        {
            crate::natives::misc::profile_process_event(self, ctx, true);
            self.slice_mut().profile_active = true;
        }
        if self.dirty_exiting() {
            // Exited by a dirty signal handler while queued for a dirty scheduler: the exit
            // ran there, only the process structure remains to be released.
            ctx.erts_proc_exit_free(self);
            return false;
        }
        true
    }

    /// The process ends with `reason`: `erts_do_exit_process` runs on this scheduler's VM view.
    fn exit_with(&mut self, ctx: &mut RunCtx<'_, crate::Process>, reason: Term) {
        self.erts_do_exit_process(&mut Vm {}, ctx, reason);
    }

    /// The end of the slice process_main ran, as the outcome erts_schedule's schedule-out
    /// reads from `p->state`: a BIF trap's backtrace PC, the deferred system tasks of a slice
    /// that yields or waits, a debug wait, then the terminated / dirty-exited / normal ends.
    // Port of erts/emulator/beam/jit/x86/process_main.cpp (context_switch / do_schedule leave
    // the slice's outcome in `p->state` for erts_schedule) and beam_jit_common.cpp
    // (beam_jit_handle_error -> terminate_proc, `jmp do_schedule`), OTP-29.1.1.
    fn slice_out(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        result: Result<RunState, VmError>,
    ) {
        if self.has_exit_cont()
            || ctx.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::FREE != 0
        {
            // Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp:304-385 (process_exit /
            // raise_exception_shared: `handle_error` returned NULL, `jmp do_schedule`),
            // OTP-29.1.1: the slice terminated the process in place (terminate_proc ->
            // erts_do_exit_process); erts_schedule reads FREE or the exit continuation, and a
            // pend-spawn wait cleared ACTIVE at its wait site.
            return;
        }
        if self.dirty_exiting() {
            // Port of erts/emulator/beam/erl_process.c:10096 (need_forced_exit), OTP-29.1.1:
            // the process already terminated while the job ran; whatever the job returned,
            // only the process structure remains to be released.
            ctx.erts_proc_exit_free(self);
            return;
        }
        self.finish_run(ctx, result)
    }

    fn finish_run(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        result: Result<RunState, VmError>,
    ) {
        match result {
            // Port of erts/emulator/beam/erl_process.c:6695-6840 (schedule_out_process),
            // OTP-29.1.1: a process with ERTS_PSFLG_DIRTY_ACTIVE_SYS is enqueued on the dirty
            // CPU run queue.
            // The schedule-out sets the ACTIVE bit others read (remote_status) instead of
            // publishing a status under the runtime lock.
            Ok(RunState::Yield) => {}
            // The wait site cleared ERTS_PSFLG_ACTIVE under the msgq lock
            // (beam_jit_wait_locked, erts_hibernate).
            Ok(RunState::Wait) => {}
            Ok(RunState::Done(term)) => {
                if trace_boot_enabled() {
                    eprintln!(
                        "arinsal boot: process {:?} done pc={:?} value={term:?} {:?}",
                        ctx.pid(),
                        self.native_pc(),
                        arinsal_term::to_owned(term).ok()
                    );
                }
                #[cfg(feature = "pf-mem-counters")]
                {
                    eprintln!(
                        "PF_MEM entry_done markers={} monitors={} spawn_constructs={} spawn_construct_ns={} spawn_fun_load_ns={} spawn_fun_setup_ns={} spawn_fun_sched_ns={}",
                        self.receive_marker_block
                            .as_ref()
                            .map_or(0, |markers| markers.len()),
                        self.monitors.iter().count(),
                        crate::PF_SPAWN_CONSTRUCTS.load(Ordering::Relaxed),
                        crate::PF_SPAWN_CONSTRUCT_NS.load(Ordering::Relaxed),
                        crate::signals::PF_SPAWN_FUN_LOAD_NS.load(Ordering::Relaxed),
                        crate::signals::PF_SPAWN_FUN_SETUP_NS.load(Ordering::Relaxed),
                        crate::signals::PF_SPAWN_FUN_SCHED_NS.load(Ordering::Relaxed)
                    );
                }
                crate::signals::process_exiting(self, ctx);
                self.exit_with(
                    ctx,
                    // erts passes `am_normal` (beam_common.c, `erts_do_exit_process(c_p, am_normal)`).
                    Term::atom(arinsal_term::atoms::NORMAL),
                )
            }
            // The BIF or NIF call that asked for a dirty scheduler set ERTS_PSFLG_DIRTY_CPU_PROC /
            // ERTS_PSFLG_DIRTY_IO_PROC in `p->state` (bif.c erts_schedule_bif, erl_nif.c
            // schedule_dirty_nif); `VmError::Dirty` only carries what was read from there.
            Err(VmError::Yield | VmError::Dirty(_)) => {}
            Err(error) => self.terminate_proc(ctx, error),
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
        crate::signals::process_exiting(self, ctx);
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
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    trace_flags: u32,
    exiting: bool,
) {
    if process.runtime.is_some() && !process.dirty_exiting() {
        Process::trace_schedule_in(process, ctx, exiting);
    }
    if trace_flags & crate::trace::F_SENSITIVE == 0
        && u64::from(trace_flags) & crate::trace::RUNNING_PROCS != 0
    {
        crate::trace::emit_process(process, ctx.pid(), crate::trace::RUNNING_PROCS, "in", &[]);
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
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    trace_flags: u32,
    exiting: bool,
) {
    if trace_flags & crate::trace::F_SENSITIVE == 0
        && u64::from(trace_flags) & crate::trace::RUNNING_PROCS != 0
    {
        crate::trace::emit_process(process, ctx.pid(), crate::trace::RUNNING_PROCS, "out", &[]);
    }
    if process.runtime.is_some()
        && ctx.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::FREE == 0
    {
        Process::trace_schedule_out(process, ctx, exiting);
    }
}
