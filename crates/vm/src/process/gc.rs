//! Port of erts/emulator/beam/erl_gc.c and erl_process.c, OTP-29.1.1.

use super::*;

/// Collect when a slice starts and the heap wants it.
///
/// The caller has already drained the outer queue, so a message that woke this
/// process is an inbox root. The new heap is sized from that message, the same
/// way `scheduler_gc_proc` sizes from `mbuf` after `erts_proc_sig_handle_incoming`.
// Port of erts/emulator/beam/erl_process.c:10415-10418 and 9558 (`scheduler_gc_proc`),
// OTP-29.1.1.
#[inline]
pub(super) fn collect_on_schedule_in(process: &mut Process, reds: &mut i32) -> bool {
    use arinsal_term::pflags::{F_DELAY_GC, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC};
    // A trapping BIF can leave dirty collection pending while it disables GC.
    let heap = &process.heap;
    if !heap.is_gc_desired_internal(heap.abi.htop, heap.abi.stop, 0)
        || heap.has_flag(F_DELAY_GC | F_DISABLE_GC)
    {
        return false;
    }
    *reds -= process.scheduler_gc_proc(*reds);
    // `calls += cost; reds -= cost; if (reds <= 0) goto sched_out_proc;` and
    // `if (p->flags & (F_DIRTY_MAJOR_GC|F_DIRTY_MINOR_GC)) goto sched_out_proc;`: a delayed
    // collection leaves at once, before the process runs an instruction on this scheduler.
    *reds <= 0 || process.heap.has_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC)
}

impl Process {
    /// Set this process's `F_DISABLE_GC` equivalent and return its previous state.
    /// Port of erts/emulator/beam/erl_process.c:11823 (`erts_set_gc_state`), OTP-29.1.1.
    pub(crate) fn set_gc_enabled(&mut self, enabled: bool) -> bool {
        let previous = self.heap.gc_enabled();
        if enabled {
            self.erts_set_gc_state_enable();
        } else {
            self.heap.set_gc_enabled(false);
        }
        previous
    }

    /// `erts_set_gc_state(c_p, 1)`: clear `F_DISABLE_GC`, move the delayed GC tasks back in
    /// front of the system task queues and set `ERTS_PSFLG_ACTIVE_SYS | ERTS_PSFLG_SYS_TASKS`
    /// in `c_p->state`. Returns whether tasks were moved.
    // Port of erts/emulator/beam/erl_process.c:11823-11935 (erts_set_gc_state), OTP-29.1.1.
    pub(crate) fn erts_set_gc_state_enable(&mut self) -> bool {
        self.heap.set_gc_enabled(true);
        // `dgc_tsk_qs = ERTS_PROC_GET_DELAYED_GC_TASK_QS(c_p); if (!dgc_tsk_qs) return 0;`
        let Some(delayed) = crate::proc_create::raw::erts_psd_set::<crate::signals::SysTaskQueues>(
            &mut self.psd,
            crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
            None,
        ) else {
            return false;
        };
        // erl_process.c:11843-11938: under STATUS the delayed tasks go in front of
        // `c_p->sys_task_qs`, and `erts_atomic32_read_bset_nob(&c_p->state,
        // DELAYED_SYS | ACTIVE_SYS | SYS_TASKS, ACTIVE_SYS | SYS_TASKS)` follows.
        arinsal_sched::erts_proc_sched_data_ref(self, |esdp| {
            arinsal_sched::RunCtx::with_current(esdp, |ctx| ctx.move_delayed_gc_tasks(*delayed))
        });
        true
    }

    /// Collect from the switched-out process and return the normal scheduler's debit.
    // Port of erts/emulator/beam/erl_process.c:9558 (scheduler_gc_proc), OTP-29.1.1.
    pub(crate) fn scheduler_gc_proc(&mut self, reds_left: i32) -> i32 {
        let fcalls = if crate::trace::saves_calls(self) {
            reds_left - CONTEXT_REDS
        } else {
            reds_left
        };
        let live = switched_out_live(self);
        self.with_arg_reg_roots(live, |process, roots| {
            process.garbage_collect_nobump(roots, 0, fcalls)
        })
    }

    /// Emit a `garbage_collection` trace event with the GC info list and `{wordsize, Size}`.
    /// Port of erts/emulator/beam/erl_trace.c:1439 (`trace_gc`), OTP-29.1.1.
    pub(super) fn trace_gc(&mut self, pid: arinsal_sched::Pid, tag: &str, size: usize) {
        // `erts_alloc(ERTS_ALC_T_TMP, (sz + 3 + 2) * sizeof(Eterm))`: the info list and the
        // `{wordsize, Size}` row it is consed onto. The block returns to the temp allocator
        // when `temp` drops, after the tracer message was copied, and stays readable: the
        // dead trace tuple on the tracee's heap fragment still points at it.
        let words = crate::natives::proc::process_gc_info_words(self, 0, 0) + 3 + 2;
        let Ok(mut temp) = arinsal_term::TemporaryTermBuffer::new(words) else {
            return;
        };
        let mut builder = TermBuilder::new(&mut temp);
        let msg = crate::natives::proc::build_process_gc_info(&mut builder, self, 0, 0);
        let Some(size) = Term::small(size as i64) else {
            return;
        };
        let tuple = builder.tuple2(crate::atom_cache::put("wordsize"), size);
        let info = builder.cons(tuple, msg);
        crate::trace::emit_process(self, pid, crate::trace::GC, tag, &[info]);
    }

    /// Collect live registers together with only on-heap mailbox message roots.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:8257 (message queue GC scan), OTP-29.1.1.
    /// A collection of a process that is not running Erlang code: its roots are the saved
    /// `c_p->arg_reg` up to `live` (`c_p->arity`), as erts' system tasks, switch-out and
    /// dirty collections root them.
    // Port of erts/emulator/beam/erl_gc.c (garbage_collect with `p->arg_reg`, `p->arity`),
    // OTP-29.1.1.
    pub(crate) fn collect_arg_reg(
        &mut self,
        live_x: usize,
        extra: &mut [Term],
        min_free: usize,
    ) -> arinsal_term::GcStats {
        self.fetch_outer_queue_for_gc();
        self.collect_arg_reg_with_fcalls(live_x, extra, min_free, self.heap.abi.fcalls)
    }

    /// Collect saved registers after the literal collector has fetched the private queues.
    // Port of erts/emulator/beam/erl_gc.c:1189 (garbage_collect with p->arg_reg), OTP-29.1.1.
    pub(crate) fn collect_arg_reg_with_fcalls(
        &mut self,
        live_x: usize,
        extra: &mut [Term],
        min_free: usize,
        fcalls: i32,
    ) -> arinsal_term::GcStats {
        self.with_arg_reg_roots(live_x, |process, roots| {
            process.garbage_collect(
                arinsal_term::raw::INVALID_HFRAG_PTR,
                roots,
                extra,
                min_free,
                fcalls,
            )
        })
    }

    /// `garbage_collect` with the root array the caller holds.
    // Port of erts/emulator/beam/erl_gc.c:870-937 (garbage_collect), OTP-29.1.1.
    pub(crate) fn collect_heap_roots_objv(
        &mut self,
        live_hf_end: usize,
        objv: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
    ) -> arinsal_term::GcStats {
        self.fetch_outer_queue_for_gc();
        self.garbage_collect(live_hf_end, objv, extra, min_free, self.heap.abi.fcalls)
    }

    /// `garbage_collect` with the reduction budget supplied by its caller.
    // Port of erts/emulator/beam/erl_gc.c:763 (garbage_collect), OTP-29.1.1.
    fn garbage_collect(
        &mut self,
        live_hf_end: usize,
        objv: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
        fcalls: i32,
    ) -> arinsal_term::GcStats {
        let stats = self.collect_roots(live_hf_end, objv, extra, min_free, false, fcalls);
        if stats.collections != 0 {
            arinsal_sched::erts_proc_sched_data_ref(self, |esdp| {
                esdp.record_garbage_collection(stats.words_reclaimed);
            });
            self.set_hibernated(false);
        }
        stats
    }

    /// Collect without changing FCALLS and return at most the caller's remaining budget.
    // Port of erts/emulator/beam/erl_gc.c:967 (erts_garbage_collect_nobump), OTP-29.1.1.
    pub(crate) fn garbage_collect_nobump(
        &mut self,
        objv: &mut [Term],
        need: usize,
        fcalls: i32,
    ) -> i32 {
        self.fetch_outer_queue_for_gc();
        let stats = self.garbage_collect(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            objv,
            &mut [],
            need,
            fcalls,
        );
        (stats.reductions as i32).min(fcalls)
    }

    /// Shrink the heap to the live data of `x[..live_x]` and the mailbox.
    // Port of erts/emulator/beam/erl_gc.c:1004 (garbage_collect_hibernate), OTP-29.1.1.
    pub(crate) fn garbage_collect_hibernate(&mut self, live_x: usize) -> arinsal_term::GcStats {
        self.fetch_outer_queue_for_gc();
        let stats = self.with_arg_reg_roots(live_x, |process, roots| {
            process.collect_roots(
                arinsal_term::raw::INVALID_HFRAG_PTR,
                roots,
                &mut [],
                0,
                true,
                process.heap.abi.fcalls,
            )
        });
        self.set_hibernated(true);
        stats
    }

    /// Fetch the outer signal queue before an on-heap collection: messages a sender
    /// installed on this heap while the process was not running are queued there and must
    /// be roots, and an attached message the fetch puts on the message queue is moved onto
    /// the heap by the collection (`move_msgs_to_heap`). The fetch is `erts_proc_sig_fetch`,
    /// the same as a receive's: an outer queue of ordinary messages joins the message queue
    /// when the middle queue is empty and receive tracing is off, otherwise the middle queue;
    /// no signal is handled.
    // Port of erts/emulator/beam/erl_gc.c:967-976 / 987-990 (erts_garbage_collect_nobump,
    // erts_garbage_collect: erts_proc_sig_fetch when `FS_ON_HEAP_MSGQ`) and
    // erl_proc_sig_queue.h:1997 / .c:1332 (erts_proc_sig_fetch, erts_proc_sig_fetch__),
    // OTP-29.1.1.
    pub(super) fn fetch_outer_queue_for_gc(&mut self) {
        if !self.gc_must_fetch_signals() {
            return;
        }
        self.probe_fetch_signals();
    }
}
