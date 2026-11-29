use super::*;

/// Shared interpreter and scheduler handles for a set of local processes.
pub(crate) struct Runtime {
    pub(crate) statistics: crate::natives::sys::StatisticsState,
    pub(crate) cpu_topology: crate::natives::erl_cpu_topology::CpuTopologyState,
    /// The node's code indexes and their code tables.
    pub(crate) code: Arc<crate::code_ix::CodeIndexes>,
    pub(crate) dirty_signal_handlers: Mutex<std::collections::HashSet<Pid>>,
    /// Pid of `erts_literal_area_collector` (an unregistered system process).
    pub(crate) literal_collector: Mutex<Option<Pid>>,
    /// `later_literal_area_switch` (`beam_bif_load.c`), the `rla_resume` thread-progress op.
    pub(crate) literal_area_switch_later_op: arinsal_sched::ErtsThrPrgrLaterOp,
    /// `erts_init_process_id` (erl_init.c): the first process, sender of the `kill` that
    /// takes down a process distribution controller (dist.c kill_dist_ctrl_proc).
    pub(crate) init_process_id: OnceLock<Pid>,
    // Set once when the scheduler starts; read without a lock like erts' scheduler data.
    /// Held for the VM lifetime (erts reads its scheduler data through globals / `esdp`, with no
    /// per-process runtime refcount).
    pub(super) scheduler: OnceLock<Arc<Scheduler<Process>>>,
    /// `process_reg` (`regtab_rwmtx`). Names are atom indexes, not strings.
    pub(crate) reg: crate::register::RegisterTable,
    pub(crate) next_trace_weak_id: AtomicU64,
    /// `erts_trace_session_0`, the legacy trace session and head of the session list.
    pub(crate) erts_trace_session_0: crate::trace::ErtsTraceSession,
    /// Intrusive `ErtsTraceSession.next/prev` list and `erts_trace_session_list_lock`.
    pub(crate) trace_session_list: crate::trace::raw::TraceSessionList,
    /// `erts_new_procs_trace_cnt` and `erts_new_ports_trace_cnt`: the number of sessions that
    /// have a tracer for new processes / new ports. `erl_create_process` and port creation
    /// walk the session list only when the count is not zero.
    pub(crate) erts_new_procs_trace_cnt: AtomicU64,
    pub(crate) erts_new_ports_trace_cnt: AtomicU64,
    /// Intrusive cleaner wait/do chains and their session references.
    pub(crate) trace_cleaner_lists: crate::trace::raw::TraceCleanerLists,
    pub(crate) ports: crate::port::PortTable,
    /// `forker_port` of sys_drivers.c: the port of the `spawn_forker` driver, through which
    /// every OS port child is forked by `erl_child_setup`.
    pub(crate) forker_port: OnceLock<arinsal_term::Term>,
    pub(crate) system_monitor: Mutex<Option<crate::natives::erts_debug::SystemMonitorState>>,
    /// `system_monitor` state of dynamic trace sessions, keyed by session id.
    pub(crate) session_monitors: Mutex<Vec<(u64, crate::natives::erts_debug::SystemMonitorState)>>,
    pub(crate) system_monitor_flags: AtomicU8,
    /// Port identifier table's free id ring, like `erts_port.ptab`.
    pub(crate) port_ids: PtabIdRing,
    /// `erl_db.c` table operations use the table and name-bucket locks directly.
    pub(crate) ets: arinsal_ets::Db,
    // g_proc_sched: suspend counts and the status other processes can observe.
    /// Asynchronous suspends of a running process that it has not yet acted on.
    // Port of erts/emulator/beam/erl_process.c:9013 (`erts_internal_suspend_process_2` pending suspend), OTP-29.1.1.
    /// Replies owed to suspenders once their suspend is active (erts sync-suspend signal).
    /// The code modification permission (`code_ix.c` `code_mod_permission`) of this node.
    pub(crate) code_mod_permission: Mutex<crate::natives::code::CodeModPermission>,
    /// The in-flight node-wide trace finisher (`trace_info_state` / `finish_bp` in
    /// `erl_bif_trace.c`). Code modification permission permits only one finisher at a time.
    pub(crate) trace_finish: Mutex<Option<Box<crate::trace_bp::TraceFinish>>>,
    /// This node's breakpoint tables and active breakpoint index.
    pub(crate) breakpoints: Arc<crate::trace_bp::BpNode>,
    /// `erlang:system_flag/2` settings of this runtime.
    pub(crate) system_flags: Mutex<crate::natives::sys::SystemFlags>,
    /// Spawn GC defaults, read without a lock (erts' `H_MIN_SIZE` and friends).
    pub(crate) gc_defaults: crate::natives::sys::GcDefaults,
    /// The persistent term store of the node, looked up once.
    pub(crate) persistent_terms: &'static arinsal_pterm::Store,
    /// `thr_prog_op` of erl_bif_persistent.c: the later-op node of a table update.
    pub(crate) persistent_term_later_op: arinsal_sched::ErtsThrPrgrLaterOp,
    /// Pid `table_updater` resumes after thread progress.
    pub(crate) persistent_term_resume_pid: std::sync::atomic::AtomicU64,
    /// Owner word `table_updater` passes to `release_update_permission`.
    pub(crate) persistent_term_resume_owner: std::sync::atomic::AtomicU64,
}

impl Runtime {
    /// Read ranges and module tables from one active code index.
    pub(crate) fn with_active_code<R>(
        &self,
        read: impl FnOnce(&[crate::beam_ranges::Range], &crate::load::CodeTables) -> R,
    ) -> R {
        self.code.with_active_code(read)
    }

    /// Catch table of this node's `erts_active_code_ix()`.
    // Port of erts/emulator/beam/code_ix.h:362 (`erts_active_code_ix` is one atomic, not
    // thread-local) and beam_catches.c:146 (`bccix[erts_active_code_ix()]`), OTP-29.1.1.
    pub(crate) fn code_indexes(&self) -> &Arc<crate::code_ix::CodeIndexes> {
        &self.code
    }

    /// Export slot selected by the process-visible code index.
    pub(crate) fn export_entry(
        &self,
        mfa: (arinsal_term::Atom, arinsal_term::Atom, u32),
        code_ix: usize,
    ) -> Option<&'static arinsal_term::ExportEntry> {
        crate::export::find_export_entry(&self.code, mfa, code_ix)
    }
}

/// Suspend-monitor pause of one process's receive timeout (erts `ErtsPausedProcTimer`): the
/// number of active suspends holding it and the time the timer had left when it was paused.
pub(crate) struct TimerPause {
    count: u32,
    /// `time_left_in_msec`; `None` when no unfired receive timer was set at the first pause
    /// (erts then creates no paused timer and the resume leaves the timer word alone).
    time_left_ms: Option<u64>,
}

/// Value and process info returned by a scheduler-backed entry process.
pub struct ScheduledResult {
    /// Owned result for differential tests and callers that need structure.
    pub term: arinsal_etf::OwnedTerm,
    /// `process_info(self(), total_heap_size)` after the call, in words.
    pub heap_words: usize,
    /// `process_info(self(), garbage_collection)`'s `minor_gcs` value, reset by a major GC.
    pub minor_gcs: u64,
}

impl ScheduledResult {
    /// The printed Erlang result, rendered when asked for: printing a bignum in decimal is
    /// quadratic in its size, as erts' `write_big` is, so no result is printed unread.
    pub fn text(&self) -> String {
        self.term.to_string()
    }
}

impl Runtime {
    #[inline]
    pub(crate) fn next_ref(&self) -> u64 {
        arinsal_sched::unique::next_ref_id()
    }

    /// The scheduler once it exists; unlike [`Runtime::scheduler`] a missing one builds no error.
    #[inline]
    pub(crate) fn scheduler_if_started(&self) -> Option<&Arc<Scheduler<Process>>> {
        self.scheduler.get()
    }

    pub(crate) fn scheduler(&self) -> Result<&Arc<Scheduler<Process>>, VmError> {
        self.scheduler
            .get()
            .ok_or_else(|| VmError::Unsupported("scheduler has stopped".into()))
    }

    /// Owned handle for the few callers that store the scheduler (ports, deferred replies).
    pub(crate) fn scheduler_arc(&self) -> Result<Arc<Scheduler<Process>>, VmError> {
        self.scheduler().cloned()
    }

    /// Read a suspended task and its active module table under scheduler ownership.
    /// Read a suspended process while its scheduler task cell is locked.
    /// Port of erts/emulator/beam/erl_debugger.c:570-600, OTP-29.1.1.
    pub(crate) fn inspect_suspended<R>(
        &self,
        pid: Pid,
        inspect: impl FnOnce(&Process, &[Arc<arinsal_loader::Module>]) -> R,
    ) -> Option<R> {
        if self.suspend_total_of(pid) == 0 {
            return None;
        }
        let scheduler = self.scheduler().ok()?;
        scheduler.inspect_waiting(pid, |target| {
            if self.suspend_total_of(pid) == 0 {
                return None;
            }
            let code = self.code.active_tables();
            Some(inspect(target, &code.modules))
        })?
    }

    /// `erts_pause_proc_timer`: one more active suspend holds `process`' receive timeout and the
    /// BIF timers aimed at it. The first pause cancels a set receive timer that has not fired
    /// and records the time it had left, so it cannot fire while the process is suspended; a
    /// timer that already fired stays fired. The count nests like erts' `pptmr->count` and
    /// `paused_bif_timers->count`.
    // Port of erts/emulator/beam/erl_hl_timer.c:2849 (erts_pause_proc_timer), :1029
    // (create_paused_proc_timer) and :2864 (erts_pause_bif_timers), OTP-29.1.1.
    pub(crate) fn erts_pause_proc_timer(&self, process: &mut Process, pid: Pid) {
        if let Some(pause) = process.timer_pause_mut() {
            pause.count += 1;
            return;
        }
        // create_paused_proc_timer: only a set timer that is neither NONE nor TIMEDOUT is paused.
        let time_left_ms = match process.receive_timeout_pos {
            Some(pos) if !process.receive_timer_timed_out() => {
                let now = self.receive_clock_now_ms();
                // CANCEL_TIMER: the timer word is cleared, so a fire racing with the pause finds
                // nothing to time out. `receive_timeout_pos` stays set, as erts keeps
                // `common.timer` non-NONE (the paused timer) and the wait does not set it again.
                if let Some(probe) = process.signal_probe() {
                    arinsal_sched::erts_cancel_proc_timer::<crate::Process>(probe.receive_timer());
                }
                Some(pos.saturating_sub(now))
            }
            _ => None,
        };
        process.slice_mut().timer_pause = Some(TimerPause {
            count: 1,
            time_left_ms,
        });
        if let Ok(scheduler) = self.scheduler() {
            scheduler.pause_target_timers(pid);
        }
    }

    /// `erts_resume_paused_proc_timer`: the last resume sets the receive timer again with the
    /// time it had left (`erts_set_proc_timer_uword(c_p, time_left)`, a zero left times out at
    /// once), and re-arms the BIF timers the pauses held.
    // Port of erts/emulator/beam/erl_hl_timer.c:2919 (erts_resume_paused_proc_timer) and :2949
    // (erts_resume_paused_bif_timers), OTP-29.1.1.
    pub(crate) fn erts_resume_proc_timer(&self, process: &mut Process, pid: Pid) {
        let Some(pause) = process.timer_pause_mut() else {
            return;
        };
        pause.count = pause.count.saturating_sub(1);
        if pause.count != 0 {
            return;
        }
        let Some(pause) = process.take_work(|work| work.timer_pause.take()) else {
            return;
        };
        if let Some(left) = pause.time_left_ms
            && process.receive_timeout_pos.is_some()
        {
            // erts_resume_paused_proc_timer clears common.timer and immediately sets it again;
            // the receive timeout position tracks that new timer for later waits.
            let timeout_pos = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
                let probe = process
                    .signal_probe()
                    .copied()
                    .expect("a live suspended process has its signal probe");
                esdp.with_c_p(&probe, process, |_, ctx| {
                    ctx.erts_set_proc_timer_uword(left)
                })
            })
            .expect("a suspended process resumes on a scheduler thread");
            if let Some(timeout_pos) = timeout_pos {
                process.receive_timeout_pos = Some(timeout_pos);
            }
        }
        if let Ok(scheduler) = self.scheduler() {
            scheduler.resume_target_timers(pid);
        }
    }

    /// Current position of the clock receive timeout positions are taken on.
    fn receive_clock_now_ms(&self) -> u64 {
        arinsal_sched::receive_timeout_pos(0)
    }

    /// Live pids in this runtime's process table.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:1515 (`erts_ptab_processes_next`), OTP-29.1.1.
    /// The process table is the set; spawn and exit do not maintain a second one.
    pub(crate) fn process_pids(&self) -> Vec<Pid> {
        let Ok(scheduler) = self.scheduler() else {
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
    pub(crate) fn process_alive(&self, pid: Pid) -> bool {
        self.scheduler()
            .is_ok_and(|scheduler| scheduler.lookup(pid))
    }

    /// Publish that `pid` now owns `bit`. False when that process has already finished
    /// exit cleanup of `bit` (erl_process.c tests the word under the process lock; the
    /// caller rolls the table update back).
    pub(crate) fn publish_proc_flag(&self, pid: Pid, bit: u32) -> bool {
        let Ok(scheduler) = self.scheduler() else {
            return false;
        };
        scheduler
            .with_proc_flags(pid, |flags| {
                !proc_flags::finished(flags, bit) && proc_flags::publish(flags, bit)
            })
            .unwrap_or(false)
    }

    /// Status of another process, derived from its scheduling state when asked.
    // Port of erts/emulator/beam/erl_process.c:9304 (erts_process_state2status), OTP-29.1.1:
    // erts reads the state word instead of having each process publish its status.
    pub(crate) fn remote_status(&self, pid: Pid) -> &'static str {
        let state = self
            .scheduler()
            .ok()
            .and_then(|scheduler| {
                scheduler.with_proc_state(pid, |state| state.load(Ordering::Acquire))
            })
            .unwrap_or(0);
        if state & arinsal_sched::psflg::EXITING != 0 {
            return "exiting";
        }
        if self.suspend_active(pid) {
            return "suspended";
        }
        if state
            & (arinsal_sched::psflg::ACTIVE
                | arinsal_sched::psflg::ACTIVE_SYS
                | arinsal_sched::psflg::DIRTY_ACTIVE_SYS)
            != 0
        {
            "runnable"
        } else {
            "waiting"
        }
    }
}
