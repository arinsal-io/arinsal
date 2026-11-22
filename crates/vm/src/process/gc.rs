use super::*;

/// Scheduling state of a hibernating process; `apply(M, F, A)` waits in X0..X2.
///
/// g_proc_sched. Port of erts/emulator/beam/beam_common.c:1568 (`erts_hibernate`), OTP-29.1.1.
pub(crate) struct HibernateCont {
    /// The BIF has discarded the stack and the executor must leave the slice.
    pub stop: bool,
    /// elixir_loop1: `hibernate/0` resumes at its call site with the stack intact.
    pub resume_in_place: bool,
}

/// Records the live arguments and scheduler handoff for `erts_hibernate`.
// Port of erts/emulator/beam/beam_common.c:1568-1600 (`erts_hibernate`), OTP-29.1.1.
pub(crate) fn begin_hibernate(
    process: &mut Process,
    live_registers: &[arinsal_term::Term],
    resume_in_place: bool,
) {
    process.gc_live = live_registers.len();
    process.heap.abi.arity = live_registers.len() as u8;
    if !resume_in_place {
        process.msgq_set_save_first();
    }
    process.cold_mut().hibernate = Some(HibernateCont {
        stop: true,
        resume_in_place,
    });
    process.set_hibernate_sched(true);
}

/// Collect when a slice starts and the heap wants it.
///
/// The caller has already drained the outer queue, so a message that woke this
/// process is an inbox root. The new heap is sized from that message, the same
/// way `scheduler_gc_proc` sizes from `mbuf` after `erts_proc_sig_handle_incoming`.
// Port of erts/emulator/beam/erl_process.c:10415-10418 and 9558 (`scheduler_gc_proc`),
// OTP-29.1.1.
#[inline]
pub(super) fn collect_on_schedule_in(process: &mut Process) -> bool {
    // ERTS_IS_GC_DESIRED is tested before anything about the saved registers is computed.
    if !process.heap.gc_after_bif_desired() {
        return false;
    }
    let live = switched_out_live(process);
    process.collect_bin_vheap_if_due(live);
    // `calls += cost; reds -= cost; if (reds <= 0) goto sched_out_proc;` and
    // `if (p->flags & (F_DIRTY_MAJOR_GC|F_DIRTY_MINOR_GC)) goto sched_out_proc;`: a delayed
    // collection leaves at once, before the process runs an instruction on this scheduler.
    process.heap.abi.fcalls <= 0
        || process
            .cold
            .as_ref()
            .is_some_and(|cold| cold.dirty_gc.is_some())
}

// g_proc_sched
pub(super) fn hibernate_resumes_in_place(process: &Process) -> bool {
    process
        .cold
        .as_ref()
        .and_then(|cold| cold.hibernate.as_ref())
        .is_some_and(|cont| cont.resume_in_place)
}

/// `erts_hibernate`'s message check: fetch, and without messages collect and fetch again.
/// Returns whether the message queue is still empty, so the process stops being active.
// Port of erts/emulator/beam/beam_common.c:1584-1596 (erts_hibernate), OTP-29.1.1.
pub(super) fn hibernate_fetch_collect(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
) -> Result<bool, VmError> {
    process.fetch_signals(ctx)?;
    if !process.inbox.is_empty() {
        return Ok(false);
    }
    hibernate_collect(process);
    process.fetch_signals(ctx)?;
    // erts_hibernate: `if (!erts_proc_sig_fetch(c_p))` clear ERTS_PSFLG_ACTIVE, under the msgq
    // lock senders enqueue under.
    Ok(process.inbox.is_empty() && ctx.clear_active_unless_queued())
}

/// `hibernate/3` with no waiting messages: shrink the heap to the `apply(M, F, A)`
/// arguments in X0..X2. Run after the BIF has unwound so no caller keeps stale terms.
// Port of erts/emulator/beam/beam_common.c:1584-1592 (erts_hibernate), OTP-29.1.1.
fn hibernate_collect(process: &mut Process) {
    // hibernate/0 reaches erts_hibernate with arity 0: no X register is live and the
    // stack stays a root. hibernate/3 keeps apply(M, F, A) in X0..X2.
    let live = if hibernate_resumes_in_place(process) {
        0
    } else {
        3
    };
    process.gc_live = live;
    process.heap.abi.arity = live as u8;
    if !process.heap.gc_enabled() {
        return;
    }
    process.garbage_collect_hibernate(live);
}

// Port of erts/emulator/beam/beam_common.c:1568 (erts_hibernate), OTP-29.1.1: the parked
// continuation is process state (`cold.hibernate`), read and cleared by the process itself.
pub(super) fn hibernate_stopped(process: &mut Process) -> bool {
    let Some(cont) = process
        .cold
        .as_mut()
        .and_then(|cold| cold.hibernate.as_mut())
    else {
        return false;
    };
    if !cont.stop {
        return false;
    }
    cont.stop = false;
    true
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
        let Some(delayed) =
            crate::proc_create::raw::erts_psd_get_mut::<crate::signals::SysTaskQueues>(
                &mut self.psd,
                crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
            )
        else {
            return false;
        };
        if delayed.is_empty() {
            return false;
        }
        let delayed = std::mem::take(delayed);
        crate::proc_create::raw::erts_psd_set::<crate::signals::SysTaskQueues>(
            &mut self.psd,
            crate::proc_create::raw::ERTS_PSD_DELAYED_GC_TASK_QS,
            None,
        );
        let sys_tasks = &mut self.cold_mut().sys_tasks;
        sys_tasks.push_delayed_front(delayed);
        let priority = sys_tasks.highest_priority();
        // erl_process.c:11921-11927: `erts_atomic32_read_bset_nob(&c_p->state,
        // DELAYED_SYS | ACTIVE_SYS | SYS_TASKS, ACTIVE_SYS | SYS_TASKS)` on `c_p` itself, at
        // the task priority the delayed queue kept elevated.
        if let Some(priority) = priority {
            arinsal_sched::erts_proc_sched_data_ref(self, |esdp| {
                arinsal_sched::RunCtx::with_current(esdp, |ctx| ctx.set_active_sys(priority))
            });
        }
        true
    }

    /// Collect after a BIF whose heap fragments outgrew the free young area.
    /// Port of erts/emulator/beam/erl_gc.c:418 (`erts_gc_after_bif_call_lhf`), OTP-29.1.1:
    /// the BIF result is the only live register.
    #[inline]
    #[cfg_attr(
        target_arch = "x86_64",
        allow(
            dead_code,
            reason = "legacy executor apply layer: on x86 only the dirty BIF continuation reached it"
        )
    )]
    pub(crate) fn gc_after_bif(&mut self, result: Term) -> Term {
        // ERTS_IS_GC_AFTER_BIF_DESIRED: heap fragments or a virtual binary heap over its size;
        // `F_DISABLE_GC` returns before any collection (erl_gc.c:403-415).
        if !self.heap.gc_after_bif_desired() {
            return result;
        }
        let mut roots = [result];
        let gc = self.collect_heap_roots_objv(&mut [], &mut roots, 0);
        crate::natives::sys::after_collection(self, gc.collections, gc.words_reclaimed);
        self.charge_gc_stats(&gc);
        roots[0]
    }

    /// Force collection with the current BEAM live-register count.
    // Port of erts/emulator/beam/erl_gc.c:1136 (`erts_garbage_collect_literals`), OTP-29.1.1.
    pub(crate) fn force_gc_live(&mut self, live: usize) {
        if !self.heap.gc_enabled() {
            self.gc_deferred = true;
            return;
        }
        let live = live.min(self.x.len());
        let gc = self.collect_arg_reg(live, &mut [], 0);
        crate::natives::sys::after_collection(self, gc.collections, gc.words_reclaimed);
    }

    /// Emit a `garbage_collection` trace event with the GC info list and `{wordsize, Size}`.
    /// Port of erts/emulator/beam/erl_trace.c:1439 (`trace_gc`), OTP-29.1.1.
    pub(super) fn trace_gc(&mut self, pid: arinsal_sched::Pid, tag: &str, size: usize) {
        let gc_info = self.heap.gc_info_words();
        let entries = [
            ("wordsize", size),
            ("old_heap_block_size", gc_info.old_heap_block_size),
            ("heap_block_size", gc_info.heap_block_size),
            ("mbuf_size", gc_info.mbuf_size),
            ("recent_size", gc_info.recent_size),
            ("stack_size", gc_info.stack_size),
            ("old_heap_size", gc_info.old_heap_size),
            ("heap_size", gc_info.heap_size),
            ("bin_vheap_size", self.heap.bin_vheap_used() as usize),
            (
                "bin_vheap_block_size",
                self.heap.bin_vheap_block_size() as usize,
            ),
            (
                "bin_old_vheap_size",
                self.heap.bin_old_vheap_used() as usize,
            ),
            (
                "bin_old_vheap_block_size",
                self.heap.bin_old_vheap_block_size() as usize,
            ),
        ];
        let mut tuples = Vec::with_capacity(entries.len());
        let mut scratch = VecHeap::new();
        for (name, value) in entries {
            let Some(value) = Term::small(value as i64) else {
                return;
            };
            let Ok(tuple) =
                TermBuilder::new(&mut scratch).tuple(&[crate::atom_cache::put(name), value])
            else {
                return;
            };
            tuples.push(tuple);
        }
        let Ok(info) = TermBuilder::new(&mut scratch).list_from_iter(tuples) else {
            return;
        };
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
        let mut x = self.take_arg_reg();
        let collected = self.collect_heap_roots_objv(&mut x[..live_x], extra, min_free);
        self.x = x;
        collected
    }

    /// `erts_garbage_collect(p, need, objv, nobj)` with the root array the caller holds.
    // Port of erts/emulator/beam/erl_gc.c:934 (garbage_collect clears F_HIBERNATED),
    // OTP-29.1.1.
    pub(crate) fn collect_heap_roots_objv(
        &mut self,
        objv: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
    ) -> arinsal_term::GcStats {
        self.set_hibernated(false);
        self.collect_roots(objv, extra, min_free, false)
    }

    /// The saved `c_p->arg_reg`, taken out while a collection roots it.
    pub(crate) fn take_arg_reg(&mut self) -> crate::proc_create::ArgRegs {
        std::mem::replace(&mut self.x, crate::proc_create::ArgRegs::empty())
    }

    /// Shrink the heap to the live data of `x[..live_x]` and the mailbox.
    // Port of erts/emulator/beam/erl_gc.c:1004 (garbage_collect_hibernate), OTP-29.1.1.
    pub(crate) fn garbage_collect_hibernate(&mut self, live_x: usize) -> arinsal_term::GcStats {
        let mut x = self.take_arg_reg();
        let stats = self.collect_roots(&mut x[..live_x], &mut [], 0, true);
        self.x = x;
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
        if self.message_queue_data() != MessageQueueData::OnHeap {
            return;
        }
        let cont = !self.sig_cont_empty();
        let start = self.sig_cont().len();
        let recv_traced = crate::trace::active()
            && self
                .self_pid()
                .is_some_and(|pid| crate::trace::flags(self, pid) & crate::trace::RECEIVE != 0);
        if self.probe_fetch_signals(recv_traced) {
            self.fetched(cont, start, recv_traced);
        }
    }

    pub(super) fn sig_cont_message_mut(payload: &mut Payload<Message>) -> Option<&mut Message> {
        match payload {
            Payload::Message(message) => Some(message),
            _ => None,
        }
    }

    pub(super) fn message_words_before(&self) -> Option<i64> {
        crate::proc_create::raw::erts_psd_get::<Vec<crate::trace_bp::ProcBpTrace>>(
            &self.psd,
            crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
        )
        .is_some_and(|entries| !entries.is_empty())
        .then(|| self.allocated_words(0))
    }

    pub(super) fn uncount_message_words(&mut self, allocated_before: Option<i64>) {
        if let Some(allocated_before) = allocated_before
            && crate::proc_create::raw::erts_psd_get::<Vec<crate::trace_bp::ProcBpTrace>>(
                &self.psd,
                crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
            )
            .is_some_and(|entries| !entries.is_empty())
        {
            let delta = self.allocated_words(0) - allocated_before;
            if delta > 0 {
                crate::trace_bp::adjust_memory_break(self, -delta);
            }
        }
    }

    /// Collect after a BIF left heap fragments larger than the free area or pushed the
    /// virtual binary heap over its limit. Exactly `x[..live_x]` are roots; a BIF result
    /// in X0 needs `live_x >= 1`.
    // Port of erts/emulator/beam/erl_gc.h:132-139 (ERTS_IS_GC_DESIRED), OTP-29.1.1: the test
    // is three compares inline, the collection itself is out of line.
    #[inline(always)]
    pub(crate) fn collect_bin_vheap_if_due(&mut self, live_x: usize) {
        if self.heap.gc_after_bif_desired() {
            self.collect_bin_vheap_now(live_x);
        }
    }

    #[inline(never)]
    fn collect_bin_vheap_now(&mut self, live_x: usize) {
        let live_x = live_x.min(self.x.len());
        let stats = self.collect_arg_reg(live_x, &mut [], 0);
        crate::natives::sys::after_collection(self, stats.collections, stats.words_reclaimed);
        self.charge_gc_stats(&stats);
    }
}
