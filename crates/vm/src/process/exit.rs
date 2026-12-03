//! Port of erts/emulator/beam/erl_process.c (process exit), OTP-29.1.1.

use super::*;
use crate::proc_create::raw::ErtsPSD;

impl Process {
    pub(crate) fn tuple(&mut self, elements: &[Term]) -> Result<Term, VmError> {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut self.heap);
        TermBuilder::new(&mut heap)
            .tuple(elements)
            .map_err(|error| VmError::Unsupported(format!("signal tuple: {error:?}")))
    }

    /// Process exit up to the release of owned ETS tables.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14290-14430 (`erts_continue_exit_process`),
    /// OTP-29.1.1: each global table is touched only when the process-local word says this
    /// process has that resource.
    fn exit_stage1(&mut self, ctx: &mut RunCtx<'_, crate::Process>, reason: Term) {
        let resources = proc_flags::resources_to_clean(ctx.exit_flags());
        let probe = self.signal_probe().expect("the exiting process holds MAIN");
        let xstate = probe.proc_xstate();
        crate::code_ix::reject_code_permissions(
            self.runtime,
            xstate,
            xstate.load(Ordering::Relaxed),
        );
        // erl_process.c:14221: the exit trace is emitted only when F_TRACE_PROCS is set.
        if crate::trace::is_traced_word(ctx.erts_trace_flags(), crate::trace::PROCS) {
            crate::trace::trace_proc(probe.process::<Process>(), "exit", &[reason]);
        }
        // Port of erts/emulator/beam/erl_process.c:14421-14464, OTP-29.1.1: releasing the
        // registered name is traced after the exit event, and only when p->reg != NULL.
        // The name lives on the process (`p->common.u.alive.reg`), so exit does not scan
        // the table. The table entry itself is released in `exit_free`.
        if resources & proc_flags::REG != 0
            && let Some(index) = self
                .runtime
                .scheduler()
                .ok()
                .and_then(|scheduler| scheduler.registered_atom_index(ctx.pid()))
        {
            crate::trace::trace_proc(
                probe.process::<Process>(),
                "unregister",
                &[Term::atom(Atom(index))],
            );
        }
        // erl_process.c:14200 (erts_trace_check_exiting) matches the system-monitor receiver.
        if resources & proc_flags::SYS_MON != 0 {
            crate::natives::erts_debug::monitor_process_exited(self, ctx.pid());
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
    pub(crate) fn exit_ets(
        runtime: &Runtime,
        psd: &std::sync::atomic::AtomicPtr<ErtsPSD>,
        c_p: &crate::erl_process::Process<crate::Process>,
        esdp: &arinsal_sched::ErtsSchedulerData<crate::Process>,
        reds: &mut isize,
        interrupted: &mut Option<arinsal_ets::OwnedTable>,
    ) -> bool {
        // erl_process.c:14362: erts_db_process_exiting runs only when F_USING_DB is set.
        if c_p.exit_flags().load(Ordering::Acquire) & proc_flags::USING_DB == 0 {
            return true;
        }
        let me = c_p.pid();
        let owner = me.to_term().expect("an exiting process has a local pid");
        while *reds > 0 {
            // FREE_OWNED_TABLE
            if let Some(table) = interrupted.as_ref() {
                crate::natives::ets::free_table_continue(c_p, esdp, table, reds);
                if *reds < 0 {
                    return false;
                }
                *interrupted = None;
                continue;
            }
            // GET_OWNED_TABLE, then UNFIX_TABLES once the owner list is empty.
            let Some(owned_table) =
                crate::natives::ets::with_owned_tables(c_p, |first| first.clone())
            else {
                let work = crate::natives::ets::with_current_fixed_tables(psd, |fixations| {
                    runtime.ets.release_fixation(fixations)
                });
                let Some(work) = work else {
                    return true;
                };
                *reds -= work as isize;
                continue;
            };
            let shared = owned_table.table();
            let table = shared.write();
            if table.options.owner != owner {
                continue;
            }
            let Some(mut table) = crate::natives::ets::give_away_to_heir(esdp, c_p, shared, table)
            else {
                continue;
            };
            table.mark_deleted();
            let mut table = arinsal_ets::Db::remove_named_tab(shared, table);
            table.free_heir_data();
            *reds -= crate::natives::ets::free_table_fixations(psd, esdp, me, &mut table) as isize;
            crate::natives::erl_db::tid_clear(esdp, shared);
            drop(table);
            *interrupted = Some(owned_table);
        }
        false
    }

    /// `ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS`: hold the literal area while the reason or a
    /// dirty-running process can access it, enable GC again (it can produce more system
    /// tasks) and answer the queued system tasks while `reds` lasts. Returns false to yield.
    // Port of erts/emulator/beam/erl_process.c:14374-14404 (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS),
    // OTP-29.1.1.
    pub(crate) fn exit_clean_sys_tasks(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reason: Term,
        block_rla_ref: &mut u32,
        reds: &mut i32,
    ) -> bool {
        if *block_rla_ref == 0 && (!reason.is_immed() || ctx.dirty_running()) {
            // `erts_block_release_literal_area` uses the current normal scheduler's index.
            let sched_ix = arinsal_sched::erts_get_scheduler_id() - 1;
            *block_rla_ref = self.persistent_terms().block_release(sched_ix);
        }
        // We enable GC again as it can produce more sys-tasks.
        self.set_gc_enabled(true);
        self.exit_cleanup_sys_tasks(ctx, reds)
    }

    /// `state = erts_atomic32_read_acqb(&p->state); if ((state & ERTS_PSFLG_SYS_TASKS) ||
    /// p->dirty_sys_tasks) { reds = cleanup_sys_tasks(p, state, reds); if (reds <= 0) goto
    /// yield; }`. Returns false to yield.
    // Port of erts/emulator/beam/erl_process.c:14399-14402 and 14487-14490, OTP-29.1.1.
    fn exit_cleanup_sys_tasks(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reds: &mut i32,
    ) -> bool {
        let state = ctx.proc_state().load(Ordering::Acquire);
        if state & arinsal_sched::psflg::SYS_TASKS != 0 || !self.dirty_sys_tasks.is_empty() {
            *reds = crate::signals::cleanup_sys_tasks(self, ctx, state, *reds);
            if *reds <= 0 {
                return false;
            }
        }
        true
    }

    /// `ERTS_CONTINUE_EXIT_FREE`: the last Erlang resources (driver users, registered name),
    /// then the links and monitors are detached into the trap state, the process leaves the
    /// process table and becomes FREE, and the `ERTS_PSD_DIST_ENTRY` a distribution process
    /// held is taken (`trap_state->dep`).
    // Port of erts/emulator/beam/erl_process.c:14406-14470 (ERTS_CONTINUE_EXIT_FREE),
    // OTP-29.1.1.
    pub(crate) fn exit_free(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        trap_state: &mut crate::proc_create::ExitCont,
    ) {
        let resources = proc_flags::resources_to_clean(ctx.exit_flags());
        if resources & proc_flags::DDLL != 0
            && let Ok(scheduler) = self.runtime.scheduler_arc()
        {
            // Port of erts/emulator/beam/erl_process.c:14415-14417
            // (ERTS_CONTINUE_EXIT_FREE), OTP-29.1.1.
            crate::ddll::proc_dead(self.runtime, &scheduler, ctx);
        }
        // ERTS_CONTINUE_EXIT_FREE releases the registered name before removing the pid from
        // the process table. The name index is stored on the process-table entry.
        if ctx.exit_flags().load(Ordering::Acquire) & proc_flags::REG != 0
            && let Ok(scheduler) = self.runtime.scheduler()
            && let Some(index) = scheduler.registered_atom_index(ctx.pid())
        {
            // Port of erts/emulator/beam/erl_process.c:14424-14426
            // (`erts_unregister_name` with `THE_NON_VALUE`), OTP-29.1.1.
            // The registered name is the last Erlang resource released, and only when
            // p->common.u.alive.reg != NULL.
            let name = Atom(index);
            let mut table = self.runtime.reg.write();
            if matches!(table.fetch(name), Some(crate::register::RegId::Proc(pid)) if pid == ctx.pid())
            {
                table.erase(name);
                scheduler.clear_registered_atom_index(ctx.pid(), index);
            }
        }
        // `trap_state->links = ERTS_P_LINKS(p)` etc.: erts_ptab_delete_element overwrites
        // the fields, so the trees are detached first.
        trap_state.links = self.links.drain();
        trap_state.monitors = self.monitors.drain();
        trap_state.lt_monitors = self.lt_monitors.drain();
        ctx.begin_exit(crate::trace::F_SENSITIVE, crate::trace::delete_unalive_refs);
        trap_state.dep = if self.heap.has_flag(arinsal_term::pflags::F_DISTRIBUTION) {
            crate::proc_create::raw::erts_psd_set_dist_entry(
                &mut self.psd,
                crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
                None,
            )
        } else {
            None
        };
    }

    /// `ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER`: priority-elevation tasks may have arrived
    /// before FREE closed the queue. Returns false to yield.
    // Port of erts/emulator/beam/erl_process.c:14480-14490
    // (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER), OTP-29.1.1.
    pub(crate) fn exit_clean_sys_tasks_after(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reds: &mut i32,
    ) -> bool {
        self.exit_cleanup_sys_tasks(ctx, reds)
    }

    /// The rest of `ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER` once its sys tasks are done:
    /// net exits of a distribution process, GC disabled so the reason does not move, and the
    /// signal queue fetched under MSGQ before the LINKS phase.
    // Port of erts/emulator/beam/erl_process.c:14492-14538
    // (ERTS_CONTINUE_EXIT_CLEAN_SYS_TASKS_AFTER), OTP-29.1.1.
    pub(crate) fn exit_net_exits_and_fetch(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        reason: Term,
        dep: Option<crate::node_tables::DistEntryRef>,
        dist_state: &mut Term,
    ) {
        if let Some(dep) = dep {
            let runtime = self.runtime;
            let reason = if reason == Term::atom(arinsal_term::atoms::KILL) {
                Term::atom(arinsal_term::atoms::KILLED)
            } else {
                reason
            };
            let _ = crate::dist::erts_do_net_exits(self, runtime, &dep, ctx.pid(), reason);
        }
        self.set_gc_enabled(false);
        // erl_process.c:14520-14532: a process rescheduled in the middle of a fragmented
        // distributed send finishes it in DIST_SEND, or the receiver keeps an incomplete
        // fragmented message. The context is the `dsend_continue_trap/1` argument.
        *dist_state = if self.heap.has_flag(arinsal_term::pflags::F_FRAGMENTED_SEND) {
            self.saved_arg_reg(0)
        } else {
            Term::NIL
        };
        crate::proc_create::raw::fetch_exit_signals(self, ctx.process());
    }

    /// `ERTS_CONTINUE_EXIT_LINKS`, `_MONITORS` and `_LT_MONITORS` from the phase in
    /// `trap_state`: each detached tree or list is deleted with `*reds` as the budget.
    /// Returns false to yield, with the phase and its drain kept in `trap_state`.
    // Port of erts/emulator/beam/erl_process.c:14540-14587 (erts_continue_exit_process,
    // ERTS_CONTINUE_EXIT_LINKS .. ERTS_CONTINUE_EXIT_LT_MONITORS), OTP-29.1.1.
    pub(crate) fn exit_links_and_monitors(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        trap_state: &mut crate::proc_create::ExitCont,
        reds: &mut i32,
    ) -> bool {
        use crate::proc_create::ExitPhase;
        let reason = trap_state.reason;
        if trap_state.phase == ExitPhase::Links {
            // erl_monitor_link.c (erts_link_tree_foreach_delete_yielding).
            let dist_links = &mut trap_state.dist_links;
            if !rbt_foreach_delete_yielding(&mut trap_state.links, reds, |link, _| {
                self.erts_proc_exit_handle_link(ctx, link, reason, dist_links)
            }) {
                return false;
            }
            trap_state.phase = ExitPhase::Monitors;
        }
        if trap_state.phase == ExitPhase::Monitors {
            let pend_spawn_monitors = &mut trap_state.pend_spawn_monitors;
            let dist_monitors = &mut trap_state.dist_monitors;
            // erl_monitor_link.c (erts_monitor_tree_foreach_delete_yielding).
            if !rbt_foreach_delete_yielding(&mut trap_state.monitors, reds, |monitor, _| {
                self.erts_proc_exit_handle_monitor(
                    ctx,
                    monitor,
                    reason,
                    pend_spawn_monitors,
                    dist_monitors,
                )
            }) {
                return false;
            }
            trap_state.phase = ExitPhase::LtMonitors;
        }
        // erl_monitor_link.c (erts_monitor_list_foreach_delete_yielding /
        // ml_dl_list_foreach_delete_yielding): at least one half per call, then the budget.
        let pend_spawn_monitors = &mut trap_state.pend_spawn_monitors;
        let dist_monitors = &mut trap_state.dist_monitors;
        while let Some(monitor) = trap_state.lt_monitors.next() {
            *reds -= self.erts_proc_exit_handle_monitor(
                ctx,
                monitor,
                reason,
                pend_spawn_monitors,
                dist_monitors,
            );
            if trap_state.lt_monitors.is_done() {
                break;
            }
            if *reds <= 0 {
                return false;
            }
        }
        if *reds <= 0 {
            *reds = 1;
        }
        true
    }

    /// `ERTS_CONTINUE_EXIT_DIST_SEND`, `_DIST_LINKS` and `_DIST_MONITORS` from the phase in
    /// `trap_state`, each on `reds = ERTS_BIF_REDS_LEFT(p)`: a send left in `dist_state`
    /// (a fragmented send of the process, or one an exit handler could not finish) goes on
    /// first, then the deferred dist links and monitors are sent from process context. Returns
    /// false to yield.
    // Port of erts/emulator/beam/erl_process.c:14600-14672 (erts_continue_exit_process,
    // ERTS_CONTINUE_EXIT_DIST_SEND .. ERTS_CONTINUE_EXIT_DIST_MONITORS), OTP-29.1.1.
    pub(crate) fn exit_dist_phases(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        trap_state: &mut crate::proc_create::ExitCont,
    ) -> bool {
        use crate::proc_create::ExitPhase;
        let reason = trap_state.reason;
        // restart:
        loop {
            let mut reds = self.heap.abi.fcalls.max(0);
            // continue_dist_send:
            if trap_state.dist_state != Term::NIL {
                let runtime = self.runtime;
                let me = ctx.pid();
                let result = trap_state
                    .dist_state
                    .with_magic_payload_mut::<crate::bif_traps::TrapContext<crate::dist::DsigSendContext>, _>(
                        |send| {
                            let result = crate::dist::dsend_continue(self, &mut send.0, me);
                            if matches!(result, Ok(crate::dist::DsendContinue::TooLarge) | Err(_)) {
                                // ERTS_DSIG_SEND_TOO_LRG: erts_kill_dist_connection.
                                send.0.kill_connection(runtime);
                            }
                            result
                        },
                    )
                    .expect("dist_state is a distribution send context");
                // erts_dsig_send bumps reductions on the process in the ctx.
                reds = self.heap.abi.fcalls.max(0);
                match result {
                    Ok(crate::dist::DsendContinue::Yield { .. }) => {
                        trap_state.dist_state = Term::NIL;
                        return false;
                    }
                    Ok(crate::dist::DsendContinue::Continue) => return false,
                    Ok(crate::dist::DsendContinue::Done | crate::dist::DsendContinue::TooLarge)
                    | Err(_) => {}
                }
                trap_state.dist_state = Term::NIL;
                if reds <= 0 {
                    return false;
                }
                continue;
            }
            match trap_state.phase {
                ExitPhase::DistSend => trap_state.phase = ExitPhase::DistLinks,
                ExitPhase::DistLinks => {
                    let dist_links = &mut trap_state.dist_links;
                    let walk = trap_state
                        .dist_links_walk
                        .get_or_insert_with(|| dist_links.drain());
                    let mut pectxt = crate::dist::ProcExitDistYield {
                        dist_state: &mut trap_state.dist_state,
                        yield_: &mut trap_state.dist_yield,
                    };
                    let done = rbt_foreach_delete_yielding(walk, &mut reds, |link, reds| {
                        crate::dist::proc_exit_handle_dist_link(
                            self,
                            ctx,
                            link,
                            reason,
                            reds,
                            &mut pectxt,
                        )
                    });
                    if !done || reds <= 0 || std::mem::take(&mut trap_state.dist_yield) {
                        return false;
                    }
                    trap_state.dist_links_walk = None;
                    trap_state.phase = ExitPhase::DistMonitors;
                }
                ExitPhase::DistMonitors => {
                    let dist_monitors = &mut trap_state.dist_monitors;
                    let walk = trap_state
                        .dist_monitors_walk
                        .get_or_insert_with(|| dist_monitors.drain());
                    let mut pectxt = crate::dist::ProcExitDistYield {
                        dist_state: &mut trap_state.dist_state,
                        yield_: &mut trap_state.dist_yield,
                    };
                    let done = rbt_foreach_delete_yielding(walk, &mut reds, |monitor, reds| {
                        crate::dist::proc_exit_handle_dist_monitor(
                            self,
                            ctx,
                            monitor,
                            reason,
                            reds,
                            &mut pectxt,
                        )
                    });
                    if !done || reds <= 0 || std::mem::take(&mut trap_state.dist_yield) {
                        return false;
                    }
                    trap_state.dist_monitors_walk = None;
                    trap_state.phase = ExitPhase::DistPendSpawnMonitors;
                    return true;
                }
                _ => return true,
            }
        }
    }

    /// One monitor of an exiting process, of its tree or of its target list; returns the
    /// reductions it cost. A pending-spawn origin moves to `pend_spawn_monitors`, a dist
    /// target with a non-immediate reason to `dist_monitors`.
    // Port of erts/emulator/beam/erl_process.c:13798 (erts_proc_exit_handle_monitor), OTP-29.1.1.
    fn erts_proc_exit_handle_monitor(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        monitor: crate::proc_create::ProcessMonitor,
        reason: Term,
        pend_spawn_monitors: &mut crate::proc_create::MonitorTree,
        dist_monitors: &mut crate::proc_create::MonitorTree,
    ) -> i32 {
        use crate::monitor_link::node_type;
        let kind = monitor.view().kind();
        if kind == node_type::MONITOR_NODES {
            crate::node_tables::erts_monitor_nodes_delete(monitor);
            return 1;
        }
        if monitor.view().is_target() {
            let half = monitor.view();
            if kind == node_type::MONITOR_RESOURCE {
                Self::erts_proc_exit_resource_monitor(ctx, monitor);
                return 1;
            }
            if kind == node_type::MONITOR_SUSPEND {
                crate::suspend::send_suspend_down(ctx, monitor);
                return 1;
            }
            if kind == node_type::MONITOR_PORT {
                let reference = half.reference_term();
                let runtime = self.runtime;
                crate::port::fire_port_monitor(runtime, ctx, half.other(), reference);
                return 1;
            }
            // ERTS_MON_TYPE_DIST_PROC: an immediate reason goes out at once without a process
            // (erts_dsig_prepare(.., NULL, ..)); any other waits for DIST_MONITORS.
            if half.info().external_origin().is_some() {
                if reason.is_immed() {
                    crate::dist::proc_exit_handle_target(self.runtime, ctx.pid(), monitor, reason);
                } else {
                    dist_monitors.insert(monitor);
                }
                return 1;
            }
            Self::erts_proc_sig_send_monitor_down(ctx, monitor, reason);
            return 1;
        }
        if kind == node_type::MONITOR_SUSPEND {
            crate::signals::erts_proc_sig_send_demonitor(ctx.esdp(), ctx.tracee(), monitor);
            return 1;
        }
        match monitor.state() {
            Some(crate::proc_create::OriginMonitor::Process(_)) => {
                crate::signals::erts_proc_sig_send_demonitor(ctx.esdp(), ctx.tracee(), monitor);
            }
            Some(crate::proc_create::OriginMonitor::Port {
                port_id: Some(port_id),
                ..
            }) => {
                crate::port::demonitor_port(self, ctx.pid(), port_id, monitor);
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
            // Origin ERTS_MON_TYPE_DIST_PROC: erts_proc_exit_dist_demonitor, `res = 100`
            // when the monitor has its connection (`dist`); without one the target part is
            // in this process's signal queue.
            Some(crate::proc_create::OriginMonitor::Distributed) => {
                let cost = if monitor.view().info().dist_target().is_some() {
                    100
                } else {
                    1
                };
                crate::dist::demonitor_remote(self.runtime, ctx.pid(), monitor);
                return cost;
            }
            _ => {}
        }
        1
    }

    // Port of erts/emulator/beam/erl_process.c:13829 (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub(super) fn erts_proc_exit_resource_monitor(
        ctx: &RunCtx<'_, crate::Process>,
        target: crate::proc_create::ProcessMonitor,
    ) {
        ctx.erts_proc_unlock_main();
        arinsal_nif::erts_fire_nif_monitor(target);
        ctx.erts_proc_lock_main();
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor_down),
    // OTP-29.1.1.
    fn erts_proc_sig_send_monitor_down(
        ctx: &mut RunCtx<'_, crate::Process>,
        target: crate::proc_create::ProcessMonitor,
        reason: Term,
    ) {
        let to = Pid::from_internal(target.view().other());
        if reason.is_pointer() {
            let node = Message::monitor_down_signal(&target, ctx.pid().into(), reason);
            ctx.proc_queue_signal(to, node);
            drop(target);
        } else {
            let _ = ctx.signal(
                to,
                arinsal_sched::Signal::MonitorDownHalf {
                    half: target,
                    reason,
                },
            );
        }
    }

    /// One link of an exiting process: a link of its tree, with the exit reason, or a link
    /// signal still queued, with `noproc`. The link is released when this returns, except a
    /// dist link with a non-immediate reason, which waits in `dist_links` for DIST_LINKS;
    /// returns the reductions it cost.
    // Port of erts/emulator/beam/erl_process.c:14068 (erts_proc_exit_handle_link), OTP-29.1.1.
    pub(super) fn erts_proc_exit_handle_link(
        &mut self,
        ctx: &mut RunCtx<'_, crate::Process>,
        node: crate::monitor_link::Link,
        reason: Term,
        dist_links: &mut crate::proc_create::LinkTree,
    ) -> i32 {
        if node.view().is_external() {
            if node.view().kind() == crate::monitor_link::node_type::LINK_DIST_PROC
                && node.view().unlinking() == 0
                && !reason.is_immed()
            {
                dist_links.insert(node);
            } else {
                crate::dist::proc_exit_handle_link(self.runtime, ctx.pid(), node, reason);
            }
            return 1;
        }
        if node.view().unlinking() != 0 {
            return 1;
        }
        if node.view().kind() == crate::monitor_link::node_type::LINK_PORT {
            let runtime = self.runtime;
            crate::port::owner_exit(runtime, ctx.pid(), reason, &[node.view().other()]);
            return 1;
        }
        let pid = Pid::from_internal(node.view().other());
        let from = Term::from(ctx.pid());
        let token = if crate::seq_trace::has_token(self) {
            crate::seq_trace::on_exit_signal(self, pid, reason)
        } else {
            Term::NIL
        };
        let signal = Message::link_exit_signal(from, from, reason, None, token);
        ctx.proc_queue_signal(pid, signal);
        drop(node);
        1
    }
}

/// `ml_rbt_foreach_delete_yielding` over a detached tree: the budget is checked before each
/// node, and a finished walk never reads as a yield (`reds <= 0 ? 1 : reds`).
// Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__, destroying and yielding) and
// erl_monitor_link.c (ml_rbt_foreach_delete_yielding), OTP-29.1.1.
fn rbt_foreach_delete_yielding<H: crate::monitor_link::NodeHandle>(
    drain: &mut crate::monitor_link::TreeDrain<H>,
    reds: &mut i32,
    mut op: impl FnMut(H, i32) -> i32,
) -> bool {
    while !drain.is_done() {
        if *reds <= 0 {
            return false;
        }
        let node = drain.next().expect("a walk that is not done has a node");
        // rbt_wrap_foreach_delete: the callback gets the reductions left.
        *reds -= op(node, *reds);
    }
    if *reds <= 0 {
        *reds = 1;
    }
    true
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
        self.heap.abi.exc.fvalue = reason.tagged_word();
        ctx.erts_set_self_exiting(|| {
            self.heap.abi.exc.freason =
                arinsal_term::exc::EXTAG_EXIT | arinsal_term::exc::EXF_PANIC;
            // KILL_CATCHES(c_p): handle_error finds no catch.
            self.heap.abi.catches = 0;
            self.heap.abi.i = crate::beam_jit_main::beam_exit() as *const core::ffi::c_void;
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
        self.heap.abi.exc.fvalue = reason.tagged_word();
        // erl_process.c:14209 cancels the receive timer before releasing the minor locks.
        ctx.erts_set_self_exiting(|| self.cancel_receive_timer());
        self.exit_stage1(ctx, reason);
        // erl_process.c:14227 (`p->u.terminate = NULL`): the continuation state starts on the
        // stack and is allocated only when the exit yields.
        crate::proc_create::raw::clear_termination_data(self);
        // Port of erts/emulator/beam/erl_process.c:14229 (erts_do_exit_process:
        // `BUMP_REDS(p, 100)`), OTP-29.1.1: the rest of the exit runs on what is left, and the
        // schedulers' wakeup_other, check_balance and check_time counters see this cost.
        crate::process::bump_fcalls(&mut self.heap.abi.fcalls, 100);
        crate::proc_create::raw::continue_exit_process(self, ctx);
    }
}
