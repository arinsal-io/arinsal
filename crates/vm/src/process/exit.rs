use super::*;

pub(super) fn exit_reason_from(process: &mut Process, error: &VmError) -> Term {
    // Port of erts/emulator/beam/beam_common.c (`handle_error`), OTP-29.1.1: the expanded
    // exception value is the value passed to `terminate_proc`; errors carry it in `fvalue`.
    let value = match error {
        VmError::Trap(trap) => trap.reason,
        VmError::Raised(raised) => {
            // Both Raised constructors keep the original process term in `fvalue`. Prefer it to
            // the detached snapshot so sub-binary sharing survives the DOWN message copy.
            let rooted = crate::native_hooks::from_raw(process.heap.abi.exc.fvalue);
            if rooted.is_pointer() || (rooted.is_immed() && !rooted.is_non_value()) {
                rooted
            } else {
                let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
                arinsal_term::from_owned(&raised.reason, &mut heap)
                    .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::SYSTEM_LIMIT))
            }
        }
        // These host-side failures have no BEAM exception value. Keep the process exit term valid
        // while matching the VM's existing generic `error` exit behavior.
        _ => Term::atom(arinsal_term::atoms::ERROR),
    };
    process.heap.abi.exc.fvalue = value.tagged_word();
    if !matches!(error, VmError::Raised(raised) if raised.class == arinsal_term::exc::Class::Error)
    {
        return value;
    }

    // Port of erts/emulator/beam/beam_common.c:685-694 (`terminate_proc` and `add_stacktrace`),
    // OTP-29.1.1: add_stacktrace forms {Value, Stacktrace} on the process heap before exit.
    // `Raised` already owns the symbolic stacktrace because `handle_error` detached it from
    // `ftrace`; rebuilding from the cleared ABI slot would treat THE_NON_VALUE as a trace.
    let VmError::Raised(raised) = error else {
        unreachable!("the error-class guard above selects Raised")
    };
    let stacktrace = {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        arinsal_term::from_owned(&raised.stack, &mut heap)
            .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::SYSTEM_LIMIT))
    };
    process.heap.abi.ftrace = stacktrace.tagged_word();
    // Converting the detached stacktrace may collect, so reload rooted terms before building.
    let value = crate::native_hooks::from_raw(process.heap.abi.exc.fvalue);
    let stacktrace = crate::native_hooks::from_raw(process.heap.abi.ftrace);
    process
        .tuple(&[value, stacktrace])
        .unwrap_or_else(|_| Term::atom(arinsal_term::atoms::SYSTEM_LIMIT))
}

impl Process {
    pub(crate) fn tuple(&mut self, elements: &[Term]) -> Result<Term, VmError> {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut self.heap);
        TermBuilder::new(&mut heap)
            .tuple(elements)
            .map_err(|error| VmError::Unsupported(format!("signal tuple: {error:?}")))
    }

    pub(super) fn notify_exit(
        &mut self,
        vm: &mut Vm,
        ctx: &mut RunCtx<'_, crate::Process>,
        reason: Term,
    ) {
        debug_assert!(reason.is_pointer() || (reason.is_immed() && !reason.is_non_value()));
        self.exit_stage1(vm, ctx, reason);
        self.set_exit_cont(Some(
            arinsal_alloc::typed::FixAllocBox::new(crate::proc_create::ExitCont {
                reason,
                timers_done: true,
                timer_yield_state: None,
                free_table: None,
                pend_spawn: false,
                pend_spawn_monitors: Default::default(),
            })
            .expect("exit continuation allocation"),
        ));
        if ctx.exit_flags().load(Ordering::Acquire) & proc_flags::BIF_TIMERS != 0 {
            let mut reds = isize::MAX;
            let mut timer_yield_state = None;
            ctx.cancel_target_timers(ctx.pid(), &mut reds, &mut timer_yield_state);
        }
        let mut reds = isize::MAX;
        let mut free_table = None;
        self.exit_ets(ctx, &mut reds, &mut free_table);
        let mut pend_spawn_monitors = self.exit_stage3(ctx, reason);
        // This synchronous exit cannot suspend: pending-spawn monitors whose child is not
        // known yet are dropped (see `crate::dist::pend_spawn_exit`).
        if let Some(runtime) = self.runtime {
            let _ = crate::dist::pend_spawn_exit(
                runtime,
                ctx.pid(),
                reason,
                None,
                &mut pend_spawn_monitors,
            );
        }
    }

    /// Process exit up to the release of owned ETS tables.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14290-14430 (`erts_continue_exit_process`),
    /// OTP-29.1.1: each global table is touched only when the process-local word says this
    /// process has that resource.
    fn exit_stage1(&mut self, vm: &mut Vm, ctx: &mut RunCtx<'_, crate::Process>, reason: Term) {
        self.final_exit_reason = Some(reason);
        let resources = proc_flags::resources_to_clean(ctx.exit_flags());
        if resources & proc_flags::CODE_PERM != 0 {
            crate::natives::code::code_mod_permission_process_exit(self, ctx.pid());
        }
        crate::natives::proc::trace_finish_process_exit(self);
        // erl_process.c:14221: the exit trace is emitted only when F_TRACE_PROCS is set.
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS) {
            crate::trace::emit(
                Some(vm),
                self,
                ctx,
                ctx.pid(),
                crate::trace::PROCS,
                "exit",
                &[reason],
            );
        }
        // Port of erts/emulator/beam/erl_process.c:14421-14464, OTP-29.1.1: releasing the
        // registered name is traced after the exit event, and only when p->reg != NULL.
        // The name lives on the process (`p->common.u.alive.reg`), so exit does not scan
        // the table. The table entry itself is released in `exit_stage3`.
        if resources & proc_flags::REG != 0
            && let Some(index) = self
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.scheduler().ok())
                .and_then(|scheduler| scheduler.registered_atom_index(ctx.pid()))
        {
            crate::trace::emit(
                Some(vm),
                self,
                ctx,
                ctx.pid(),
                crate::trace::PROCS,
                "unregister",
                &[Term::atom(Atom(index))],
            );
        }
        // erl_process.c:14200 (erts_trace_check_exiting) matches the system-monitor receiver.
        if resources & proc_flags::SYS_MON != 0 {
            crate::natives::erts_debug::monitor_process_exited(self, ctx.pid());
        }
        // delete_all_trace_refs walks p->common.tracee.first_ref, which is NULL when untraced.
        if ctx.erts_trace_flags() != 0 {
            crate::trace::retain_exiting(ctx);
        }
        // Port of erts/emulator/beam/erl_process.c:14318-14353
        // (ERTS_CONTINUE_EXIT_BLCKD_MSHED / ERTS_CONTINUE_EXIT_BLCKD_NMSHED), OTP-29.1.1.
        crate::natives::sys::release_multi_scheduling_blocks(self);
        // g_proc_sched: a terminating suspender releases every suspend it acquired.
        // g_port_fix: close owned ports synchronously on the termination path.
        // Node monitors live in the process monitor tree; the global table is
        // consulted only when this process registered one (dist.c:6732).
        if resources & proc_flags::NODE_MON != 0 {
            crate::node_tables::lock().forget_node_monitors(ctx.pid());
        }
    }

    /// Release the tables this exiting process owns, `reds` reductions at a time. Returns
    /// whether all of them are released; otherwise the process yields and calls again.
    ///
    /// Port of erts/emulator/beam/erl_db.c:5031 (erts_db_process_exiting), OTP-29.1.1.
    fn exit_ets(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reds: &mut isize,
        interrupted: &mut Option<(arinsal_ets::DeletingTable, arinsal_ets::Garbage)>,
    ) -> bool {
        // erl_process.c:14362: erts_db_process_exiting runs only when F_USING_DB is set.
        if ctx.exit_flags().load(Ordering::Acquire) & proc_flags::USING_DB == 0 {
            return true;
        }
        let (Some(runtime), Some(owner)) = (self.runtime, ctx.pid().to_term()) else {
            return true;
        };
        // FREE_OWNED_TABLE: finish the table whose release was interrupted.
        if let Some((deleting, mut garbage)) = interrupted.take() {
            if !garbage.step(reds) {
                *interrupted = Some((deleting, garbage));
                return false;
            }
            let owner = ctx.pid();
            crate::natives::ets::finish_free_table(
                ctx,
                arinsal_sched::ERTS_PROC_LOCK_MAIN,
                deleting,
                owner,
                arinsal_sched::ERTS_P2P_FLG_ALLOW_OTHER_X,
            );
        }
        // GET_OWNED_TABLE
        loop {
            if *reds <= 0 {
                return false;
            }
            let me = ctx.pid();
            let Some(owned_table) = crate::natives::ets::with_owned_tables(
                ctx,
                arinsal_sched::ERTS_PROC_LOCK_MAIN,
                me,
                arinsal_sched::ERTS_P2P_FLG_ALLOW_OTHER_X,
                |first| first.clone(),
            )
            .expect("an exiting process is in the process table until its ptab delete") else {
                break;
            };
            let tid = owned_table.tid();
            let info = {
                let registry = runtime.ets.read().unwrap();
                registry.get(&tid).ok().map(|table| {
                    (
                        table.options.named_table.then(|| table.name()),
                        table.options.heir,
                    )
                })
            };
            // The direct owner-list table identity remains linked through FREE_OWNED_TABLE.
            let (name, heir) = info.expect("an owned table is in the ETS registry");
            let transfer_changed = |expected: arinsal_ets::Heir| {
                runtime
                    .ets
                    .read()
                    .unwrap()
                    .get(&tid)
                    .ok()
                    .is_none_or(|table| {
                        let same_heir = table.options.heir.is_some_and(|current| {
                            current.pid == expected.pid
                                && current.started_interval == expected.started_interval
                                && current.transfer == expected.transfer
                                && current.data == expected.data
                        });
                        table.options.owner != owner || !same_heir
                    })
            };
            {
                // Port of erts/emulator/beam/erl_db.c:4898-4900 (give_table_to_heir),
                // OTP-29.1.1: an owner that is its own heir keeps, and so deletes, the table.
                let heir = heir.filter(|heir| heir.pid != owner);
                if let Some(heir) = heir
                    && let Some(pid) = Pid::from_term(heir.pid)
                    && !heir.transfer
                {
                    // Port of erts/emulator/beam/erl_db.c:4910-4930 (give_table_to_heir),
                    // OTP-29.1.1: `{heir, Pid}` hands the table over without a message.
                    let alive = runtime.scheduler().is_ok_and(|scheduler| {
                        scheduler.started_interval(pid) == Some(heir.started_interval)
                    });
                    if alive {
                        let moved = crate::natives::ets::move_owned_table(
                            runtime,
                            ctx,
                            arinsal_sched::ERTS_PROC_LOCK_MAIN,
                            &tid,
                            (me, arinsal_sched::ERTS_P2P_FLG_ALLOW_OTHER_X),
                            (pid, None),
                            Some(heir),
                        )
                        .is_ok();
                        if moved {
                            continue;
                        }
                        // give_away_to_heir drops db_lock while waiting for recipient MAIN, then
                        // rechecks both owner and heir after db_lock is reacquired.
                        if transfer_changed(heir) {
                            continue;
                        }
                    }
                } else if let Some(heir) = heir
                && let Some(pid) = Pid::from_term(heir.pid)
                // erl_db.c:4908: a heir that died and whose pid was reused keeps nothing.
                && runtime.scheduler().is_ok_and(|scheduler| {
                    scheduler.started_interval(pid) == Some(heir.started_interval)
                }) {
                    let mut heap = arinsal_term::VecHeap::new();
                    // Port of erts/emulator/beam/erl_db.c:4959-4962
                    // (send_ets_transfer_message), OTP-29.1.1.
                    let tab = match name {
                        Some(name) => Ok(Term::atom(name)),
                        None => runtime
                            .ets
                            .read()
                            .unwrap()
                            .tid_term(&tid, &mut heap)
                            .map_err(|_| arinsal_term::TermError::BadArg),
                    };
                    let message_term = tab.and_then(|tab| {
                        let from = ctx.pid().to_term().ok_or(arinsal_term::TermError::BadArg)?;
                        arinsal_term::TermBuilder::new(&mut heap).tuple(&[
                            Term::atom(arinsal_term::atoms::ETS_TRANSFER),
                            tab,
                            from,
                            heir.data,
                        ])
                    });
                    if let Ok(message_term) = message_term {
                        // erl_db.c:4914: the heir's F_USING_DB bit, so its exit releases the table.
                        let moved = crate::natives::ets::move_owned_table(
                            runtime,
                            ctx,
                            arinsal_sched::ERTS_PROC_LOCK_MAIN,
                            &tid,
                            (me, arinsal_sched::ERTS_P2P_FLG_ALLOW_OTHER_X),
                            (pid, Some(message_term)),
                            Some(heir),
                        )
                        .is_ok();
                        if moved {
                            continue;
                        }
                        if transfer_changed(heir) {
                            continue;
                        }
                    }
                }
            }
            // FREE_OWNED_TABLE: release storage, then delete_owned_table under STATUS.
            let (mut garbage, fixations, fixation_nodes, deleting) = {
                let mut registry = runtime.ets.write().unwrap();
                registry
                    .detach(&tid, |deleting| {
                        crate::natives::erl_db::delete_sched_table(ctx.esdp(), deleting);
                    })
                    .expect("an owned table is in the ETS registry")
            };
            let fixation_work =
                crate::natives::ets::free_table_fixations(self, ctx, me, fixation_nodes)
                    .expect("ETS fixation system task scheduling");
            debug_assert_eq!(fixation_work, fixations);
            // FREE_OWNED_TABLE
            *reds -= fixation_work as isize;
            if !garbage.step(reds) {
                *interrupted = Some((deleting, garbage));
                return false;
            }
            crate::natives::ets::finish_free_table(
                ctx,
                arinsal_sched::ERTS_PROC_LOCK_MAIN,
                deleting,
                me,
                arinsal_sched::ERTS_P2P_FLG_ALLOW_OTHER_X,
            );
        }
        // UNFIX_TABLES
        let fixation_work = crate::natives::ets::with_current_fixed_tables(self, |fixations, _| {
            runtime.ets.write().unwrap().release_fixations(fixations)
        });
        *reds -= fixation_work as isize;
        true
    }

    /// Process exit after its tables are released: pending signals, names, links and monitors.
    /// Returns the pending-spawn monitors the MONITORS phase moved aside
    /// (`ErtsProcExitContext.pend_spawn_monitors`).
    fn exit_stage3(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reason: Term,
    ) -> crate::proc_create::MonitorTree {
        let mut pend_spawn_monitors = crate::proc_create::MonitorTree::default();
        // Port of erts/emulator/beam/erl_process.c:14374-14392
        // (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS), OTP-29.1.1. Keep the literal area alive
        // through system task replies while the reason or a dirty-running process can access it.
        if (!reason.is_immed() || ctx.dirty_running())
            && self.slice().is_none_or(|work| work.rla_block.is_none())
        {
            // `erts_block_release_literal_area` uses the current normal scheduler's index.
            let sched_ix = ctx
                .scheduler_id()
                .expect("literal release runs on a normal scheduler")
                - 1;
            let block = self.persistent_terms().block_release(sched_ix);
            self.slice_mut().rla_block = Some(block);
        }
        crate::signals::cleanup_sys_tasks(self, ctx);
        // delete_all_trace_refs (erl_trace.c:3774) is a no-op when first_ref is NULL.
        if ctx.erts_trace_flags() != 0 {
            crate::trace::delete_unalive_refs(ctx, self);
            crate::trace::clear(ctx);
        }
        let resources = proc_flags::resources_to_clean(ctx.exit_flags());
        if resources & proc_flags::DDLL != 0
            && let Some(runtime) = self.runtime
            && let Ok(scheduler) = runtime.scheduler_arc()
        {
            // Port of erts/emulator/beam/erl_process.c:14415-14417
            // (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1.
            crate::ddll::proc_dead(&scheduler, ctx.pid());
        }
        // ERTS_CONTINUE_EXIT_FREE releases the registered name before removing the pid from
        // the process table. The name index is stored on the process-table entry.
        if ctx.exit_flags().load(Ordering::Acquire) & proc_flags::REG != 0
            && let Some(runtime) = &self.runtime
            && let Ok(scheduler) = runtime.scheduler()
            && let Some(index) = scheduler.registered_atom_index(ctx.pid())
        {
            // Port of erts/emulator/beam/erl_process.c:14424-14426
            // (`erts_unregister_name` with `THE_NON_VALUE`), OTP-29.1.1.
            // The registered name is the last Erlang resource released, and only when
            // p->common.u.alive.reg != NULL.
            let name = Atom(index);
            let mut table = runtime.reg.write();
            if matches!(table.fetch(name), Some(crate::register::RegId::Proc(pid)) if pid == ctx.pid())
            {
                table.erase(name);
                scheduler.clear_registered_atom_index(ctx.pid(), index);
            }
        }
        // Port of erts/emulator/beam/erl_process.c:14470-14504
        // (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER), OTP-29.1.1: after the name is gone,
        // the exit of an F_DISTRIBUTION process runs erts_do_net_exits on its dist entry
        // (`ERTS_PROC_SET_DIST_ENTRY(p, NULL)`): a distribution controller's connection, or
        // net_kernel's `erts_this_dist_entry`.
        if self.heap.has_flag(arinsal_term::pflags::F_DISTRIBUTION)
            && let Some(runtime) = self.runtime
        {
            let reason = if reason == Term::atom(arinsal_term::atoms::KILL) {
                Term::atom(arinsal_term::atoms::KILLED)
            } else {
                reason
            };
            let dep = crate::proc_create::raw::erts_psd_set_dist_entry(
                &mut self.psd,
                crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
                None,
            );
            if let Some(dep) = dep {
                let _ = crate::dist::erts_do_net_exits(self, runtime, &dep, ctx.pid(), reason);
            }
        }
        // Port of erts/emulator/beam/erl_process.c:14438-14456
        // (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1: unregister the name, then mark the pid
        // dead in the process table. Later exit phases process links, monitors and signals.
        ctx.begin_exit();
        // Further publishes fail with `NoProcess` and the watcher synthesizes DOWN.
        // Signals already queued are installed before we notify.
        let spawn_replies = self.absorb_exit_signals(ctx);
        let links = self.links.drain();
        for node in links {
            self.erts_proc_exit_handle_link(ctx, node, reason);
        }
        // Suspend monitors are handled with the process monitor phase, after links.
        crate::suspend::release_on_exit(self, ctx);
        crate::suspend::down_on_exit(self, ctx);
        // Port of erts/emulator/beam/erl_process.c:13829 (erts_proc_exit_handle_monitor,
        // ERTS_MON_TYPE_RESOURCE): erts_fire_nif_monitor.
        if let Some(cold) = self.cold.as_mut() {
            for (_, monitor) in std::mem::take(&mut cold.resource_monitors) {
                monitor.fire(ctx.pid().into());
            }
        }
        // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor): the target
        // halves, of remote origins in the monitor tree and of local ones in the list.
        let monitors = self.monitors.drain();
        for monitor in monitors {
            if monitor.view().is_target() {
                let half = monitor.view();
                let reference = half.reference();
                if half.kind() == crate::monitor_link::node_type::MONITOR_PORT {
                    if let Some(runtime) = self.runtime.as_ref() {
                        crate::port::fire_port_monitor(runtime, half.other(), reference);
                    }
                    continue;
                }
                if half.info().external_origin().is_some() {
                    crate::dist::proc_exit_handle_target(self.runtime, ctx.pid(), monitor, reason);
                    continue;
                }
                let pid = Pid::from_data(half.other());
                if reason.is_pointer() {
                    if let Ok(message) = down_message_on_sender(
                        self,
                        reference,
                        half.reference_creator(),
                        half.info(),
                        ctx.pid(),
                        reason,
                    ) {
                        let _ = ctx.signal(
                            pid,
                            arinsal_sched::Signal::MonitorDownMsg {
                                reference,
                                message: Box::new(message),
                            },
                        );
                    }
                } else {
                    let _ = ctx.signal(
                        pid,
                        arinsal_sched::Signal::MonitorDownImmediate {
                            reference,
                            reason: reason.word(),
                        },
                    );
                }
                continue;
            }
            match monitor.state() {
                Some(crate::proc_create::OriginMonitor::Process(_)) => {
                    let target = Pid::from_data(monitor.view().other());
                    let _ = ctx.signal(target, arinsal_sched::Signal::DemonitorOrigin(monitor));
                }
                Some(crate::proc_create::OriginMonitor::Port {
                    port_id: Some(port_id),
                    ..
                }) => {
                    crate::port::demonitor_port(self, ctx.pid(), *port_id, monitor);
                }
                // Port of erts/emulator/beam/erl_process.c:13931-13935
                // (erts_proc_exit_handle_monitor, ERTS_ML_FLG_SPAWN_PENDING) with dist.c:665
                // (erts_dist_pend_spawn_exit_parent_setup), OTP-29.1.1: a pending-spawn
                // monitor moves aside; a reply that arrives from now on is saved for this
                // process by the distribution code.
                Some(crate::proc_create::OriginMonitor::Distributed)
                    if monitor.view().spawn_pending() =>
                {
                    if crate::dist::pend_spawn_exit_parent_setup(&monitor) {
                        pend_spawn_monitors.insert(monitor);
                    }
                }
                // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_monitor,
                // origin ERTS_MON_TYPE_DIST_PROC): erts_proc_exit_dist_demonitor.
                Some(crate::proc_create::OriginMonitor::Distributed) => {
                    crate::dist::demonitor_remote(self.runtime, ctx.pid(), monitor);
                }
                _ => {}
            }
        }
        let lt_monitors = self.lt_monitors.drain();
        for target in lt_monitors {
            let half = target.view();
            let reference = half.reference();
            if half.kind() == crate::monitor_link::node_type::MONITOR_PORT {
                if let Some(runtime) = self.runtime.as_ref() {
                    crate::port::fire_port_monitor(runtime, half.other(), reference);
                }
                continue;
            }
            let pid = Pid::from_data(half.other());
            if reason.is_pointer() {
                if let Ok(message) = down_message_on_sender(
                    self,
                    reference,
                    half.reference_creator(),
                    half.info(),
                    ctx.pid(),
                    reason,
                ) {
                    let _ = ctx.signal(
                        pid,
                        arinsal_sched::Signal::MonitorDownMsg {
                            reference,
                            message: Box::new(message),
                        },
                    );
                }
            } else {
                let _ = ctx.signal(
                    pid,
                    arinsal_sched::Signal::MonitorDownImmediate {
                        reference,
                        reason: reason.word(),
                    },
                );
            }
        }
        // Port of erl_process.c:14589 (ERTS_CONTINUE_EXIT_HANDLE_PROC_SIG) for the spawn replies
        // fetched before the links phase (erl_proc_sig_queue.c:5927
        // handle_dist_spawn_reply_exiting): they answer with the actual exit reason.
        if let Some(runtime) = self.runtime {
            for shared in &spawn_replies {
                crate::dist::handle_dist_spawn_reply_exiting(
                    runtime,
                    ctx.pid(),
                    reason,
                    shared,
                    &mut pend_spawn_monitors,
                );
            }
        }
        pend_spawn_monitors
    }

    /// One link of an exiting process: a link of its tree, with the exit reason, or a link
    /// signal still queued, with `noproc`. The link is released when this returns.
    // Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_link), OTP-29.1.1.
    pub(super) fn erts_proc_exit_handle_link(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        node: crate::monitor_link::Link,
        reason: Term,
    ) {
        if node.view().is_external() {
            crate::dist::proc_exit_handle_link(self.runtime, ctx.pid(), node, reason);
            return;
        }
        if node.view().unlinking() != 0 {
            return;
        }
        if node.view().kind() == crate::monitor_link::node_type::LINK_PORT {
            if let Some(runtime) = self.runtime {
                crate::port::owner_exit(
                    runtime,
                    ctx.pid(),
                    reason,
                    &[crate::proc_create::port_of_link_key(node.view().other())],
                );
            }
            return;
        }
        let pid = Pid::from_data(node.view().other());
        if self.runtime.as_ref().is_some_and(|runtime| {
            crate::dist::forward_link_exit_if_proxy(runtime, pid, ctx.pid(), reason)
        }) {
            return;
        }
        if let Ok(mut message) = Message::copy_from(reason) {
            // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal),
            // OTP-29.1.1: the exit signal carries the exiting process's token and counts as
            // a send.
            if crate::seq_trace::has_token(self)
                && let Some(token) = crate::seq_trace::on_exit_signal(self, ctx, pid, reason)
            {
                message.attach_seq_token(token);
            }
            let _ = ctx.signal(pid, arinsal_sched::Signal::ExitLinked(Box::new(message)));
        }
    }
}

// Port of erts/emulator/beam/beam_common.c (terminate_proc, EXF_LOG branch), OTP-29.1.1.
pub(super) fn report_process_error(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    reason: Term,
) {
    let Some(runtime) = process.runtime else {
        return;
    };
    let Some(pid) = ctx.pid().to_term() else {
        return;
    };
    let node_name =
        { crate::node_tables::is_alive().then(|| crate::node_tables::this_node().0.to_owned()) };
    let format = if node_name.is_some() {
        "Error in process ~p on node ~p with exit value:~n~p~n"
    } else {
        "Error in process ~p with exit value:~n~p~n"
    };
    let built = (|| -> Result<Term, VmError> {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        let mut builder = TermBuilder::new(&mut heap);
        let mut values = vec![pid];
        if let Some(node_name) = node_name {
            values.push(Term::atom(
                arinsal_term::global_atoms()
                    .intern(&node_name)
                    .map_err(|error| VmError::Unsupported(format!("node atom: {error:?}")))?,
            ));
        }
        values.push(reason);
        builder
            .list_from_iter(values)
            .map_err(|error| VmError::Unsupported(format!("process error args: {error:?}")))
    })();
    let group_leader = process
        .group_leader
        .and_then(Pid::to_term)
        .unwrap_or(Term::NIL);
    if let Ok(args) = built {
        crate::utils::send_error_term_to_logger(runtime, ctx.pid(), group_leader, format, args);
    }
}

impl Process {
    /// Make the running process exiting with `reason`: `c_p->fvalue = reason`, EXITING and
    /// ACTIVE set and SUSPENDED and the dirty work bits cleared in `c_p->state`, `freason =
    /// EXTAG_EXIT | EXF_PANIC`, its catches killed and `c_p->i = beam_exit`, where it
    /// terminates when it next runs code. The process is running (on this scheduler or as a
    /// dirty signal handler's target), so the state change enqueues nothing.
    ///
    /// Port of erts/emulator/beam/erl_process.c:13519 (erts_set_self_exiting) and :13485
    /// (set_self_exiting: change_proc_schedule_state), OTP-29.1.1.
    pub(crate) fn erts_set_self_exiting(&mut self, ctx: &RunCtx<'_, crate::Process>, reason: Term) {
        self.set_self_exiting(ctx, reason);
        self.heap.abi.exc.freason = arinsal_term::exc::EXTAG_EXIT | arinsal_term::exc::EXF_PANIC;
        // KILL_CATCHES(c_p): handle_error finds no catch.
        self.heap.abi.catches = 0;
        self.heap.abi.i = crate::beam_jit_main::beam_exit() as *const core::ffi::c_void;
    }

    /// `set_self_exiting(c_p, reason, NULL, NULL, NULL)`: `c_p->fvalue = reason`, then EXITING and
    /// ACTIVE set and SUSPENDED and the dirty work bits cleared in `c_p->state`.
    // Port of erts/emulator/beam/erl_process.c:13485 (set_self_exiting), OTP-29.1.1.
    fn set_self_exiting(&mut self, ctx: &RunCtx<'_, crate::Process>, reason: Term) {
        use arinsal_sched::psflg;
        self.heap.abi.exc.fvalue = reason.tagged_word();
        let state = ctx.proc_state();
        let _ = state.fetch_update(Ordering::AcqRel, Ordering::Acquire, |st| {
            Some((st & !(psflg::SUSPENDED | psflg::DIRTY_WORK)) | psflg::EXITING | psflg::ACTIVE)
        });
    }

    /// `erts_set_self_exiting(c_p, reason)` from code that holds only `c_p`
    /// (`garbage_collect` killing a process over its `max_heap_size`): the state word is
    /// reached through the scheduler `c_p` runs on (`erts_proc_sched_data(c_p)`).
    // Port of erts/emulator/beam/erl_gc.c:875-878 (garbage_collect: `reds == -2`), OTP-29.1.1.
    pub(crate) fn erts_set_self_exiting_c_p(&mut self, reason: Term) {
        arinsal_sched::erts_proc_sched_data(self, |process, esdp| {
            RunCtx::with_current(esdp, |ctx| process.erts_set_self_exiting(ctx, reason))
        })
        .flatten()
        .expect("erts_set_self_exiting: c_p runs on a scheduler");
    }

    /// `erts_atomic32_read_nob(&c_p->state) & ERTS_PSFLG_EXITING` from code that holds only
    /// `c_p`. A process that runs on no scheduler (built by a unit test) has no state word and
    /// is not exiting.
    // Port of erts/emulator/beam/erl_gc.c:780-782 (garbage_collect: `state & ERTS_PSFLG_EXITING`),
    // OTP-29.1.1.
    pub(crate) fn erts_c_p_state_exiting(&mut self) -> bool {
        arinsal_sched::erts_proc_sched_data(self, |_, esdp| {
            RunCtx::with_current(esdp, |ctx| {
                ctx.proc_state().load(Ordering::Relaxed) & arinsal_sched::psflg::EXITING != 0
            })
        })
        .flatten()
        .unwrap_or(false)
    }

    /// `ERTS_PROC_IS_EXITING(c_p)`: EXITING or FREE in `c_p->state`.
    // Port of erts/emulator/beam/erl_process.h (ERTS_PROC_IS_EXITING), OTP-29.1.1.
    pub(crate) fn erts_proc_is_exiting(ctx: &RunCtx<'_, crate::Process>) -> bool {
        ctx.proc_state().load(Ordering::Acquire)
            & (arinsal_sched::psflg::EXITING | arinsal_sched::psflg::FREE)
            != 0
    }

    /// Terminate the process: everything up to the owned ETS tables now, the tables a slice of
    /// reductions at a time, and the rest once they are released. Ends with the process FREE
    /// in `p->state`, or yielded with its continuation in `p->u.terminate`; the schedule-out
    /// reads which from the process.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14171 (erts_do_exit_process), OTP-29.1.1.
    pub(crate) fn erts_do_exit_process(
        &mut self,
        vm: &mut Vm,
        ctx: &mut RunCtx<'_, crate::Process>,
        reason: Term,
    ) {
        debug_assert!(reason.is_pointer() || (reason.is_immed() && !reason.is_non_value()));
        // erl_process.c:14186: a system process (the first process and the
        // erl_system_process_otp ones) that terminates brings the node down.
        if ctx.static_flags() & crate::proc_create::ERTS_STC_FLG_SYSTEM_PROC != 0 {
            let show = |term: Option<Term>| {
                term.and_then(|term| arinsal_term::to_owned(term).ok())
                    .map_or_else(|| "?".to_owned(), |owned| owned.to_string())
            };
            crate::natives::node::erts_exit_dump(&format!(
                "System process {} terminated: {}",
                show(ctx.pid().to_term()),
                show(Some(reason)),
            ));
        }
        // erl_process.c:14173: `p->arity = 0`, no live registers.
        self.heap.abi.arity = 0;
        // erl_process.c:14191 (`set_self_exiting(p, reason, NULL, NULL, NULL)`): the process is
        // EXITING from here on, as erts_do_exit_process leaves it for the rest of the exit.
        self.set_self_exiting(ctx, reason);
        // erts finishes a parked fragmented send in ERTS_CONTINUE_EXIT_DIST_SEND, before the
        // distribution links and monitors are signalled; here that is before any exit work.
        crate::bif_traps::finish_parked_dsend(self, ctx.pid());
        self.exit_stage1(vm, ctx, reason);
        // erl_process.c:14227 (`p->u.terminate = NULL`): the continuation state starts on the
        // stack and is allocated only when the exit yields.
        self.set_exit_cont(None);
        let state = crate::proc_create::ExitCont {
            reason,
            timers_done: false,
            timer_yield_state: None,
            free_table: None,
            pend_spawn: false,
            pend_spawn_monitors: Default::default(),
        };
        // Port of erts/emulator/beam/erl_process.c:14229 (erts_do_exit_process:
        // `BUMP_REDS(p, 100)`), OTP-29.1.1: the rest of the exit runs on what is left, and the
        // schedulers' wakeup_other, check_balance and check_time counters see this cost.
        crate::process::bump_fcalls(self, 100);
        self.continue_exit(vm, ctx, state)
    }

    /// Resume a yielded exit from its continuation in `p->u.terminate`.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14270 (erts_continue_exit_process: `trap_state
    /// = p->u.terminate`), OTP-29.1.1.
    pub(crate) fn erts_continue_exit_process(
        &mut self,
        vm: &mut Vm,
        ctx: &mut RunCtx<'_, crate::Process>,
    ) {
        let state = self
            .take_exit_cont()
            .expect("a continued exit has its p->u.terminate")
            .into_inner();
        self.continue_exit(vm, ctx, state)
    }

    /// The interruptible part of process exit: yields, keeping the continuation in
    /// `p->u.terminate`, when the reductions run out, and finishes FREE (ptab delete, state
    /// bit, delete_process). The `in_exiting` / `out_exiting` events of a resumed exit are
    /// the scheduler's (`trace_schedule_in` / `trace_schedule_out`).
    ///
    /// Port of erts/emulator/beam/erl_process.c:14270-14830 (erts_continue_exit_process),
    /// OTP-29.1.1.
    fn continue_exit(
        &mut self,
        vm: &mut Vm,
        ctx: &mut RunCtx<'_, crate::Process>,
        mut state: crate::proc_create::ExitCont,
    ) {
        let zero = [Term::small(0).expect("small zero")];
        let runtime = self.runtime.expect("an exiting process has a runtime");
        if !state.pend_spawn {
            let initial = self.heap.abi.fcalls.max(0) as isize;
            let mut reds = initial;
            if !state.timers_done {
                if ctx.exit_flags().load(Ordering::Acquire) & proc_flags::BIF_TIMERS != 0 {
                    state.timers_done = ctx.cancel_target_timers(
                        ctx.pid(),
                        &mut reds,
                        &mut state.timer_yield_state,
                    );
                } else {
                    state.timers_done = true;
                }
                if !state.timers_done || reds <= 0 {
                    crate::process::bump_fcalls(
                        self,
                        (initial - reds).clamp(i32::MIN as isize, i32::MAX as isize) as i32,
                    );
                    self.set_exit_cont(Some(
                        arinsal_alloc::typed::FixAllocBox::new(state)
                            .expect("exit continuation allocation"),
                    ));
                    #[cfg(target_arch = "x86_64")]
                    {
                        self.heap.abi.i = crate::beam_jit_main::beam_continue_exit() as *const _;
                    }
                    return;
                }
            }
            if reds <= 0 {
                self.set_exit_cont(Some(
                    arinsal_alloc::typed::FixAllocBox::new(state)
                        .expect("exit continuation allocation"),
                ));
                #[cfg(target_arch = "x86_64")]
                {
                    self.heap.abi.i = crate::beam_jit_main::beam_continue_exit() as *const _;
                }
                return;
            }
            // Port of erts/emulator/beam/erl_process.c (erts_continue_exit_process: `reds =
            // ERTS_BIF_REDS_LEFT(p)` ... `BUMP_REDS(p, reds_used)`), OTP-29.1.1.
            let done = self.exit_ets(ctx, &mut reds, &mut state.free_table);
            crate::process::bump_fcalls(
                self,
                (initial - reds).clamp(i32::MIN as isize, i32::MAX as isize) as i32,
            );
            if !done {
                // erl_process.c:14800-14819 (yield: `p->u.terminate = trap_state`).
                self.set_exit_cont(Some(
                    arinsal_alloc::typed::FixAllocBox::new(state)
                        .expect("exit continuation allocation"),
                ));
                // `p->i = (ErtsCodePtr) beam_continue_exit` (erl_process.c:14819).
                #[cfg(target_arch = "x86_64")]
                {
                    self.heap.abi.i = crate::beam_jit_main::beam_continue_exit() as *const _;
                }
                return;
            }
            crate::trace::emit(
                Some(vm),
                self,
                ctx,
                ctx.pid(),
                crate::trace::EXITING,
                "out_exited",
                &zero,
            );
            state.pend_spawn_monitors = self.exit_stage3(ctx, state.reason);
            state.pend_spawn = true;
        }
        // Port of erts/emulator/beam/erl_process.c:14674-14697
        // (ERTS_CONTINUE_EXIT_DIST_PEND_SPAWN_MONITORS), OTP-29.1.1.
        if !state.pend_spawn_monitors.is_empty() {
            // Signals that still reach the exiting process are handled as erts does while it
            // is suspended (erl_proc_sig_queue.c:7426 erts_proc_exit_handle_signal), so they
            // do not keep re-queueing it.
            let spawn_replies = self.absorb_exit_signals(ctx);
            for shared in &spawn_replies {
                crate::dist::handle_dist_spawn_reply_exiting(
                    runtime,
                    ctx.pid(),
                    state.reason,
                    shared,
                    &mut state.pend_spawn_monitors,
                );
            }
            let pid = ctx.pid();
            let wait = matches!(
                crate::dist::pend_spawn_exit(
                    runtime,
                    pid,
                    state.reason,
                    Some(&mut || ctx.erts_suspend(self)),
                    &mut state.pend_spawn_monitors,
                ),
                crate::dist::PendSpawnExit::Wait
            );
            if wait {
                // dist.c:758-790 (erts_dist_pend_spawn_exit_parent_wait suspended the process
                // under `dist->mtx`; the exit yields at this phase, erl_process.c:14800). The
                // process stays active: ERTS_PSFLG_SUSPENDED keeps it out of the run queues
                // until the one erts_resume of the spawn reply or the connection loss.
                self.set_exit_cont(Some(
                    arinsal_alloc::typed::FixAllocBox::new(state)
                        .expect("exit continuation allocation"),
                ));
                // `p->i = (ErtsCodePtr) beam_continue_exit` (erl_process.c:14819).
                #[cfg(target_arch = "x86_64")]
                {
                    self.heap.abi.i = crate::beam_jit_main::beam_continue_exit() as *const _;
                }
                return;
            }
        }
        // erts finishes a suspended updater's table_updater even when the process is killed,
        // which releases the permission; the update is already published here.
        self.persistent_terms()
            .release_update_permission(crate::natives::sys::persistent_owner(ctx.pid()));
        // ERTS_CONTINUE_EXIT_FREE / ERTS_CONTINUE_EXIT_DONE: FREE in `p->state`, then
        // delete_process.
        ctx.erts_proc_exit_free(self);
    }
}
