//! Port of erts/emulator/beam/erl_process.c (process exit), OTP-29.1.1.

use super::*;
use crate::monitor_link::{Link, node_type};
use crate::proc_create::raw::{self, DbCleanupState, ErtsPSD};
use crate::proc_create::{
    DbCleanup, ErtsProcExitContext, ExitPhase, ExitYieldState, LinkTree, MonitorTree,
    ProcessMonitor, TargetMonitorList,
};

impl Process {
    /// Release the tables this exiting process owns, on the reductions the process has left.
    /// Returns whether all of them are released, with the reductions used bumped on the
    /// process; otherwise the process yields and calls again with `yield_state`.
    ///
    /// Port of erts/emulator/beam/erl_db.c:5031 (erts_db_process_exiting), OTP-29.1.1.
    pub(crate) fn exit_ets(
        p: &mut crate::CP<'_>,
        psd: &std::sync::atomic::AtomicPtr<ErtsPSD>,
        esdp: &crate::ErtsSchedulerData,
        yield_state: &mut Option<DbCleanupState>,
    ) -> bool {
        // erl_process.c:14362: erts_db_process_exiting runs only when F_USING_DB is set.
        let c_p = p.proc_ptr();
        let me = c_p.pid();
        let owner = me.to_term().expect("an exiting process has a local pid");
        let initial_reds = p.heap().abi.fcalls.max(0) as isize;
        let mut reds = initial_reds;
        let mut state = yield_state
            .as_mut()
            .map_or(DbCleanup::GetOwnedTable, |saved| *saved.state_mut());
        loop {
            state = match state {
                DbCleanup::GetOwnedTable => {
                    match crate::db::Db::get_owned_table(&c_p) {
                        // Done with owned tables; now fixations.
                        None => DbCleanup::UnfixTables,
                        Some(owned_table) => {
                            let shared = owned_table.table();
                            let table = shared.write();
                            // Ownership may have changed since we looked up the table.
                            let table = if table.owner() != owner {
                                None
                            } else if table.heir() != Term::atom(arinsal_term::atoms::NONE)
                                && table.heir() != owner
                            {
                                crate::natives::ets::give_away_to_heir(c_p, shared, table)
                            } else {
                                Some(table)
                            };
                            if let Some(mut table) = table {
                                table.mark_deleted();
                                let mut table = crate::db::Db::remove_named_tab(shared, table);
                                table.free_heir_data();
                                reds -= crate::natives::erl_db::free_fixations_locked(
                                    psd, esdp, me, &mut table,
                                ) as isize;
                                crate::natives::erl_db::tid_clear(esdp, shared);
                                drop(table);
                                DbCleanup::FreeOwnedTable(owned_table)
                            } else {
                                DbCleanup::GetOwnedTable
                            }
                        }
                    }
                }
                DbCleanup::FreeOwnedTable(table) => {
                    crate::natives::ets::free_table_continue(&c_p, &table, &mut reds);
                    if reds < 0 {
                        state = DbCleanup::FreeOwnedTable(table);
                        break;
                    }
                    DbCleanup::GetOwnedTable
                }
                DbCleanup::UnfixTables => {
                    let fix = crate::natives::ets::with_current_fixed_tables(psd, |fixations| {
                        let fix = fixations.first()?;
                        fixations.fixed_tabs_delete(fix);
                        Some(fix)
                    });
                    let Some(fix) = fix else {
                        *yield_state = None;
                        crate::natives::bif::bump_reds(p, (initial_reds - reds) as i32);
                        return true;
                    };
                    reds -= crate::natives::erl_db::proc_cleanup_fixed_table(fix) as isize;
                    DbCleanup::UnfixTables
                }
            };
            if reds <= 0 {
                break;
            }
        }
        // yield:
        match yield_state {
            Some(saved) => *saved.state_mut() = state,
            None => *yield_state = Some(DbCleanupState::new(state)),
        }
        false
    }

    /// `ERTS_CONTINUE_EXIT_LINKS`, `_MONITORS` and `_LT_MONITORS` from `phase`
    /// (`trap_state->phase`): each detached tree or list is deleted with `*reds` as the budget.
    /// Returns false to yield, with the walk kept in `yield_state`.
    // Port of erts/emulator/beam/erl_process.c:14540-14587 (erts_continue_exit_process,
    // ERTS_CONTINUE_EXIT_LINKS .. ERTS_CONTINUE_EXIT_LT_MONITORS), OTP-29.1.1.
    pub(crate) fn exit_links_and_monitors(
        phase: &mut ExitPhase,
        yield_state: &mut ExitYieldState,
        links: &mut LinkTree,
        monitors: &mut MonitorTree,
        lt_monitors: &mut TargetMonitorList,
        pectxt: &mut ErtsProcExitContext,
        reds: &mut i32,
    ) -> bool {
        if *phase == ExitPhase::Links {
            *reds = yield_state.with(|yield_state| {
                links.foreach_delete_yielding(yield_state, *reds as isize, |link, reds| {
                    Self::erts_proc_exit_handle_link(link, pectxt, reds) as isize
                })
            }) as i32;
            if *reds <= 0 {
                return false;
            }
            *phase = ExitPhase::Monitors;
        }
        let mut handle_monitor =
            |monitor, reds| Self::erts_proc_exit_handle_monitor(monitor, pectxt, reds) as isize;
        if *phase == ExitPhase::Monitors {
            *reds = yield_state.with(|yield_state| {
                monitors.foreach_delete_yielding(yield_state, *reds as isize, &mut handle_monitor)
            }) as i32;
            if *reds <= 0 {
                return false;
            }
            *phase = ExitPhase::LtMonitors;
        }
        *reds = yield_state.with_list(|yield_state| {
            lt_monitors.foreach_delete_yielding(yield_state, *reds as isize, handle_monitor)
        }) as i32;
        *reds > 0
    }

    /// One monitor of an exiting process, of its tree, of its target list or still queued as a
    /// signal; returns the reductions it cost. The monitor is released or handed on, except a
    /// pending-spawn origin, which moves to `pectxt.pend_spawn_monitors`, and a dist target
    /// with a non-immediate reason, which moves to `pectxt.dist_monitors`.
    // Port of erts/emulator/beam/erl_process.c:13798 (erts_proc_exit_handle_monitor), OTP-29.1.1.
    pub(crate) fn erts_proc_exit_handle_monitor(
        mon: ProcessMonitor,
        pectxt: &mut ErtsProcExitContext,
        _reds: isize,
    ) -> i32 {
        let (c_p, reason) = (pectxt.c_p, pectxt.reason);
        let mut p = crate::CP::bif_p(c_p.cast());
        let kind = mon.view().kind();
        if mon.view().is_target() {
            // We are being watched.
            match kind {
                node_type::MONITOR_SUSPEND | node_type::MONITOR_PROC => {
                    let from = Term::from(p.pid());
                    crate::process::erts_proc_sig_send_monitor_down(
                        Some(&mut p),
                        from,
                        mon,
                        reason,
                    );
                }
                node_type::MONITOR_PORT => {
                    let port = mon.view().other();
                    // A port that is gone leaves the half here, to be released.
                    let mut mon = Some(mon);
                    p.process().erts_proc_unlock_main();
                    crate::port::port_tab_id2port_sflgs(
                        port,
                        crate::drv::SFLGS_INVALID_LOOKUP,
                        |prt| {
                            let tmon = mon.take().expect("one port lookup");
                            crate::port::io::erts_fire_port_monitor(&prt, tmon);
                        },
                    );
                    p.process().erts_proc_lock_main();
                }
                node_type::MONITOR_RESOURCE => {
                    p.process().erts_proc_unlock_main();
                    arinsal_nif::erts_fire_nif_monitor(mon);
                    p.process().erts_proc_lock_main();
                }
                node_type::MONITOR_DIST_PROC => {
                    // An immediate reason goes out at once without a process; any other
                    // waits for DIST_MONITORS.
                    if reason.is_immed() {
                        crate::dist::proc_exit_handle_target(p.pid(), mon, reason);
                    } else {
                        pectxt.dist_monitors.insert(mon);
                    }
                }
                _ => unreachable!("invalid target monitor type"),
            }
            return 1;
        }
        // We are watching someone else.
        match kind {
            node_type::MONITOR_SUSPEND | node_type::MONITOR_PROC => {
                crate::erl_proc_sig_queue::erts_proc_sig_send_demonitor(
                    Some(p.process()),
                    p.pid().into(),
                    false,
                    mon,
                );
            }
            node_type::MONITOR_TIME_OFFSET => {
                crate::natives::erl_time_sup::erts_demonitor_time_offset(mon);
            }
            node_type::MONITOR_NODE => mon.release_node_monitor(),
            node_type::MONITOR_NODES => crate::node_tables::erts_monitor_nodes_delete(mon),
            node_type::MONITOR_PORT => {
                // `am_undefined` when the name the monitor was made with had no port.
                let port = mon.view().other();
                if port.is_port() {
                    crate::port::demonitor_port(&mut p, port, mon);
                }
            }
            // Just release it.
            node_type::MONITOR_DIST_PORT | node_type::MONITOR_ALIAS => {}
            node_type::MONITOR_DIST_PROC => {
                if mon.view().spawn_pending() {
                    // A reply that arrives from now on is saved for this process by the
                    // distribution code; a monitor it cannot set up is dropped.
                    if crate::dist::pend_spawn_exit_parent_setup(&mon) {
                        pectxt.pend_spawn_monitors.insert(mon);
                    }
                } else if crate::dist::dist_demonitor_origin(p.process(), mon) {
                    return 100;
                }
            }
            _ => unreachable!("invalid origin monitor type"),
        }
        1
    }

    /// One link of an exiting process: a link of its tree, with the exit reason, or a link
    /// signal still queued, with `noproc`. The link is released or handed on, except a dist
    /// link with a non-immediate reason, which waits in `pectxt.dist_links` for DIST_LINKS;
    /// returns the reductions it cost.
    // Port of erts/emulator/beam/erl_process.c:14068 (erts_proc_exit_handle_link), OTP-29.1.1.
    pub(crate) fn erts_proc_exit_handle_link(
        lnk: Link,
        pectxt: &mut ErtsProcExitContext,
        _reds: isize,
    ) -> i32 {
        let reason = pectxt.reason;
        let mut p = crate::CP::bif_p(pectxt.c_p.cast());
        match lnk.view().kind() {
            node_type::LINK_PROC => {
                if lnk.view().unlinking() == 0 {
                    let from = Term::from(p.pid());
                    let token = p.heap().abi.seq_trace_token;
                    crate::process::erts_proc_sig_send_link_exit(
                        Some(&mut p),
                        from,
                        lnk,
                        reason,
                        token,
                    );
                }
            }
            node_type::LINK_PORT => {
                if lnk.view().unlinking() == 0 {
                    // erts_port_exit(NULL, FORCE_SCHED | BROKEN_LINK, prt, c_p->common.id,
                    // reason, NULL) of a port that is not closing or exiting.
                    let from = p.pid();
                    crate::port::port_tab_lookup_port(
                        lnk.view().other(),
                        crate::drv::SFLGS_INVALID_LOOKUP,
                        |prt| crate::port::drv_sig::exit_for_process_termination(prt, from, reason),
                    );
                }
            }
            node_type::LINK_DIST_PROC => {
                if lnk.view().unlinking() == 0 && !reason.is_immed() {
                    pectxt.dist_links.insert(lnk);
                } else {
                    crate::dist::proc_exit_handle_link(&mut p, lnk, reason);
                }
            }
            // A noproc exit signal for the external port is in the signal queue: just release
            // the link.
            node_type::LINK_DIST_PORT => {
                let deleted = lnk.dist_delete_other();
                lnk.release_external(deleted);
            }
            _ => unreachable!("unexpected link type"),
        }
        1
    }
}

impl crate::CP<'_> {
    /// `ERTS_CONTINUE_EXIT_DIST_SEND`, `_DIST_LINKS`, `_DIST_MONITORS` and
    /// `_DIST_PEND_SPAWN_MONITORS` from the phase in `trap_state`, on the exit's budget
    /// `*reds`: a send left in `dist_state` (a fragmented send of the process, or one an exit
    /// handler could not finish) goes on first, then the deferred dist links, monitors and
    /// pending spawns are sent from process context. Returns false to yield.
    // Port of erts/emulator/beam/erl_process.c:14600-14697 (erts_continue_exit_process,
    // ERTS_CONTINUE_EXIT_DIST_SEND .. ERTS_CONTINUE_EXIT_DIST_PEND_SPAWN_MONITORS),
    // OTP-29.1.1.
    pub(crate) fn exit_dist_phases(
        &mut self,
        phase: &mut ExitPhase,
        yield_state: &mut ExitYieldState,
        pectxt: &mut ErtsProcExitContext,
        reds: &mut i32,
    ) -> bool {
        // restart:
        loop {
            // continue_dist_send:
            if pectxt.dist_state != Term::NIL {
                let result = pectxt
                    .dist_state
                    .with_magic_payload_mut::<crate::bif_traps::TrapContext<crate::dist::ErtsDSigSendContext>, _>(
                        |send| {
                            let result = crate::dist::dsend_continue(self, &mut send.0);
                            if result == crate::dist::DsigSendRes::TooLarge {
                                // ERTS_DSIG_SEND_TOO_LRG: erts_kill_dist_connection.
                                send.0.kill_connection();
                            }
                            result
                        },
                    )
                    .expect("dist_state is a distribution send context");
                // erts_dsig_send bumps reductions on the process in the ctx.
                *reds = self.heap().abi.fcalls.max(0);
                match result {
                    crate::dist::DsigSendRes::Yield => {
                        pectxt.dist_state = Term::NIL;
                        return false;
                    }
                    crate::dist::DsigSendRes::Continue => return false,
                    crate::dist::DsigSendRes::Ok | crate::dist::DsigSendRes::TooLarge => {}
                }
                pectxt.dist_state = Term::NIL;
                if *reds <= 0 {
                    return false;
                }
                continue;
            }
            match *phase {
                ExitPhase::DistSend => *phase = ExitPhase::DistLinks,
                ExitPhase::DistLinks => {
                    *reds = yield_state.with(|yield_state| {
                        LinkTree::foreach_delete_yielding_member(
                            pectxt,
                            |pectxt| &mut pectxt.dist_links,
                            yield_state,
                            *reds as isize,
                            |link, pectxt, reds| {
                                crate::dist::proc_exit_handle_dist_link(link, pectxt, reds) as isize
                            },
                        )
                    }) as i32;
                    if *reds <= 0 || pectxt.yield_ {
                        return false;
                    }
                    *phase = ExitPhase::DistMonitors;
                }
                ExitPhase::DistMonitors => {
                    *reds = yield_state.with(|yield_state| {
                        MonitorTree::foreach_delete_yielding_member(
                            pectxt,
                            |pectxt| &mut pectxt.dist_monitors,
                            yield_state,
                            *reds as isize,
                            |monitor, pectxt, reds| {
                                crate::dist::proc_exit_handle_dist_monitor(monitor, pectxt, reds)
                                    as isize
                            },
                        )
                    }) as i32;
                    if *reds <= 0 || pectxt.yield_ {
                        return false;
                    }
                    *phase = ExitPhase::DistPendSpawnMonitors;
                }
                ExitPhase::DistPendSpawnMonitors => {
                    if let Some(monitor) = pectxt.wait_pend_spawn_monitor.take() {
                        *reds -= crate::dist::proc_exit_handle_pend_spawn_monitors(
                            monitor,
                            pectxt,
                            *reds as isize,
                        );
                        if *reds <= 0 || pectxt.yield_ {
                            return false;
                        }
                    }
                    *reds = yield_state.with(|yield_state| {
                        MonitorTree::foreach_delete_yielding_member(
                            pectxt,
                            |pectxt| &mut pectxt.pend_spawn_monitors,
                            yield_state,
                            *reds as isize,
                            |monitor, pectxt, reds| {
                                crate::dist::proc_exit_handle_pend_spawn_monitors(
                                    monitor, pectxt, reds,
                                ) as isize
                            },
                        )
                    }) as i32;
                    return *reds > 0 && !pectxt.yield_;
                }
                _ => unreachable!("the dist phases are the last ones before DONE"),
            }
        }
    }
}

impl CP<'_> {
    /// Make the running process exiting with `reason`: `c_p->fvalue = reason`, EXITING and
    /// ACTIVE set and SUSPENDED and the dirty work bits cleared in `c_p->state`, `freason =
    /// EXTAG_EXIT | EXF_PANIC`, its catches killed and `c_p->i = beam_exit`, where it
    /// terminates when it next runs code. The process is running (on this scheduler or as a
    /// dirty signal handler's target), so the state change enqueues nothing.
    ///
    /// Port of erts/emulator/beam/erl_process.c:13519 (erts_set_self_exiting) and :13485
    /// (set_self_exiting: change_proc_schedule_state), OTP-29.1.1.
    pub(crate) fn erts_set_self_exiting(&mut self, reason: Term) {
        crate::erts_proc_sched_data_ref(self.process(), |_| ())
            .expect("erts_set_self_exiting: c_p runs on a scheduler");
        self.set_self_exiting(reason, |c_p| {
            let abi = &mut c_p.heap_mut().abi;
            abi.exc.freason = arinsal_term::exc::EXTAG_EXIT | arinsal_term::exc::EXF_PANIC;
            // KILL_CATCHES(c_p): handle_error finds no catch.
            abi.catches = 0;
            abi.i = crate::beam_jit_main::beam_exit();
        });
    }
}

impl Process {
    /// `erts_atomic32_read_nob(&c_p->state) & ERTS_PSFLG_EXITING` from code that holds only
    /// `c_p`.
    // Port of erts/emulator/beam/erl_gc.c:780-782 (garbage_collect: `state & ERTS_PSFLG_EXITING`),
    // OTP-29.1.1.
    pub(crate) fn erts_c_p_state_exiting(&self) -> bool {
        self.heap
            .abi
            .state
            .read_nob()
            .intersects(crate::psflg::EXITING)
    }

    /// `ERTS_PROC_IS_EXITING(c_p)`: EXITING or FREE in `c_p->state`.
    // Port of erts/emulator/beam/erl_process.h (ERTS_PROC_IS_EXITING), OTP-29.1.1.
    pub(crate) fn erts_proc_is_exiting(c_p: &crate::Process) -> bool {
        c_p.proc_state()
            .read_acqb()
            .intersects(crate::psflg::EXITING | crate::psflg::FREE)
    }
}

impl crate::CP<'_> {
    /// Start the exit of the running process and run it on its reductions. Ends with the
    /// process FREE in `p->state`, or yielded with its continuation in `p->u.terminate`; the
    /// schedule-out reads which from the process.
    ///
    /// Port of erts/emulator/beam/erl_process.c:14171 (erts_do_exit_process), OTP-29.1.1.
    pub(crate) fn erts_do_exit_process(&mut self, reason: Term) {
        debug_assert!(reason.is_pointer() || (reason.is_immed() && !reason.is_non_value()));
        // erl_process.c:14186: a system process (the first process and the
        // erl_system_process_otp ones) that terminates brings the node down.
        if self
            .heap()
            .abi
            .static_flags
            .intersects(crate::proc_create::ERTS_STC_FLG_SYSTEM_PROC)
        {
            let mut slogan = b"System process ".to_vec();
            arinsal_arith::printf_term::erts_printf_t(&mut slogan, self.process().id(), -1);
            slogan.extend_from_slice(b" terminated: ");
            arinsal_arith::printf_term::erts_printf_t(&mut slogan, reason, -1);
            crate::natives::node::erts_exit_dump(&slogan);
        }
        // erl_process.c:14173: `p->arity = 0`, no live registers.
        self.heap_mut().abi.arity = 0;
        // erl_process.c:14191 (`set_self_exiting(p, reason, NULL, NULL, NULL)`): the process is
        // EXITING from here on, as erts_do_exit_process leaves it for the rest of the exit.
        crate::erts_proc_sched_data(self, |process, esdp| {
            process.set_self_exiting(reason, |c_p| {
                // erl_process.c:14199 (`ERTS_IS_P_TRACED_FL(p, F_TRACE_CALLS)`).
                if crate::trace::is_traced_word(
                    c_p.process().erts_trace_flags(),
                    crate::trace::CALL,
                ) {
                    raw::schedule_time_break(
                        c_p,
                        crate::trace_bp::ERTS_BP_CALL_TIME_SCHEDULE_EXITING,
                    );
                }
                crate::erl_trace::erts_trace_check_exiting(c_p.pid());
                // erl_process.c:14208 (`if (ERTS_PTMR_IS_SET(p)) erts_cancel_proc_timer(p)`):
                // the word, not the receive flags, says whether a timer is set; a suspend
                // leaves its paused timer there with the flags clear.
                if c_p
                    .process()
                    .receive_timer()
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != 0
                {
                    c_p.erts_cancel_proc_timer();
                }
            });
            let xstate = &process.process().heap.abi.xstate;
            crate::code_ix::reject_code_permissions(xstate, xstate.read_nob());
            // erl_process.c:14221: the exit trace is emitted only when F_TRACE_PROCS is set.
            crate::trace::trace_proc(process.process(), arinsal_term::atoms::EXIT, &[reason]);
            // erl_process.c:14227 (`p->u.terminate = NULL`): the continuation state starts on the
            // stack and is allocated only when the exit yields.
            raw::clear_termination_data(process.process());
            // Port of erts/emulator/beam/erl_process.c:14229 (erts_do_exit_process:
            // `BUMP_REDS(p, 100)`), OTP-29.1.1: the rest of the exit runs on what is left.
            crate::natives::bif::bump_reds(process, 100);
            raw::continue_exit_process(process.as_ptr(), esdp);
        })
        .expect("erts_do_exit_process runs in the process's slice");
    }
}
