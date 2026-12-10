//! Port of erts/emulator/beam/erl_gc.c and erl_process.c, OTP-29.1.1.

use super::*;

/// Collect when a slice starts and the heap wants it.
///
/// The caller has already drained the outer queue, so a message that woke this
/// process is a message queue root. The new heap is sized from that message, the same
/// way `scheduler_gc_proc` sizes from `mbuf` after `erts_proc_sig_handle_incoming`.
// Port of erts/emulator/beam/erl_process.c:10415-10418 and 9558 (`scheduler_gc_proc`),
// OTP-29.1.1.
#[inline]
pub(super) fn collect_on_schedule_in(c_p: &mut CP<'_>, reds: &mut i32) -> bool {
    use crate::proc_create::raw;
    use arinsal_term::pflags::{F_DELAY_GC, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC};
    // A trapping BIF can leave dirty collection pending while it disables GC.
    if !raw::is_gc_desired(c_p) || raw::process_flags(c_p) & (F_DELAY_GC | F_DISABLE_GC) != 0 {
        return false;
    }
    *reds -= raw::scheduler_gc_proc(c_p.as_ptr(), *reds);
    // `calls += cost; reds -= cost; if (reds <= 0) goto sched_out_proc;` and
    // `if (p->flags & (F_DIRTY_MAJOR_GC|F_DIRTY_MINOR_GC)) goto sched_out_proc;`: a delayed
    // collection leaves at once, before the process runs an instruction on this scheduler.
    *reds <= 0 || raw::process_flags(c_p) & (F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) != 0
}

impl CP<'_> {
    /// Set this process's `F_DISABLE_GC` equivalent and return its previous state.
    /// Port of erts/emulator/beam/erl_process.c:11823 (`erts_set_gc_state`), OTP-29.1.1.
    pub(crate) fn set_gc_enabled(&mut self, enabled: bool) -> bool {
        let previous = self.heap().gc_enabled();
        if enabled {
            self.erts_set_gc_state_enable();
        } else {
            self.heap_mut().set_gc_enabled(false);
        }
        previous
    }

    /// `erts_set_gc_state(c_p, 1)`: clear `F_DISABLE_GC`, move the delayed GC tasks back in
    /// front of the system task queues and set `ERTS_PSFLG_ACTIVE_SYS | ERTS_PSFLG_SYS_TASKS`
    /// in `c_p->state`. Returns whether tasks were moved.
    // Port of erts/emulator/beam/erl_process.c:11823-11935 (erts_set_gc_state), OTP-29.1.1.
    pub(crate) fn erts_set_gc_state_enable(&mut self) -> bool {
        crate::proc_create::raw::erts_set_gc_state_enable(self.as_ptr())
    }

    /// Charge `cost` reductions for a collection against FCALLS, which stops at zero.
    // Port of erts/emulator/beam/bif.h (BUMP_REDS) as used by erl_gc.c
    // (`erts_gc_after_bif_call_lhf`, `erts_garbage_collect`), OTP-29.1.1.
    pub(crate) fn bump_gc_reds(&mut self, cost: u32) {
        crate::natives::bif::bump_reds(self, cost.min(i32::MAX as u32) as i32);
    }

    /// Emit a `garbage_collection` trace event with the GC info list and `{wordsize, Size}`.
    /// Port of erts/emulator/beam/erl_trace.c:1439 (`trace_gc`), OTP-29.1.1.
    pub(super) fn trace_gc(&mut self, tag: arinsal_term::Atom, size: usize) {
        // `erts_alloc(ERTS_ALC_T_TMP, (sz + 3 + 2) * sizeof(Eterm))`: the info list and the
        // `{wordsize, Size}` row it is consed onto. The block returns to the temp allocator
        // when `temp` drops, after the tracer message was copied, and stays readable: the
        // dead trace tuple on the tracee's heap fragment still points at it.
        let words = crate::natives::proc::process_gc_info_words(self.process(), 0, 0) + 3 + 2;
        let Ok(mut temp) = arinsal_term::TemporaryTermBuffer::new(words) else {
            return;
        };
        let mut builder = TermBuilder::new(&mut temp);
        let msg = crate::natives::proc::build_process_gc_info(&mut builder, self.process(), 0, 0);
        let Some(size) = Term::small(size as i64) else {
            return;
        };
        let tuple = builder.tuple2(Term::atom(arinsal_term::atoms::WORDSIZE), size);
        let info = builder.cons(tuple, msg);
        crate::trace::trace_gc(self.process(), tag, info);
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
        crate::proc_create::raw::fetch_outer_queue_for_gc(self.as_ptr());
        let fcalls = self.heap().abi.fcalls;
        self.garbage_collect(
            live_hf_end,
            arinsal_term::GcRootRange::from_slice(objv),
            extra,
            min_free,
            fcalls,
            0,
        )
    }

    /// `garbage_collect` with the reduction budget supplied by its caller.
    // Port of erts/emulator/beam/erl_gc.c:763 (garbage_collect), OTP-29.1.1.
    pub(crate) fn garbage_collect(
        &mut self,
        live_hf_end: usize,
        objv: arinsal_term::GcRootRange<'_>,
        extra: &mut [Term],
        min_free: usize,
        fcalls: i32,
        max_young_gen_usage: usize,
    ) -> arinsal_term::GcStats {
        let stats = self.collect_roots(
            live_hf_end,
            objv,
            extra,
            (min_free, max_young_gen_usage),
            false,
            fcalls,
        );
        if stats.collections != 0 {
            crate::erts_proc_sched_data_ref(self.process(), |esdp| {
                esdp.record_garbage_collection(stats.words_reclaimed);
            });
            self.heap_mut()
                .set_flag(arinsal_term::pflags::F_HIBERNATED, false);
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
        crate::proc_create::raw::fetch_outer_queue_for_gc(self.as_ptr());
        let stats = self.garbage_collect(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            arinsal_term::GcRootRange::from_slice(objv),
            &mut [],
            need,
            fcalls,
            0,
        );
        (stats.reductions as i32).min(fcalls)
    }

    /// `erts_garbage_collect(p, need, objv, nobj)`: collect (or delay the collection) so
    /// that `need` words fit, with `objv` as roots, and bump the reductions it costs.
    // Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(crate) fn erts_garbage_collect(&mut self, need: usize, objv: &mut [Term]) {
        let stats =
            self.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, objv, &mut [], need);
        if stats.reductions != 0 {
            self.bump_gc_reds(stats.reductions);
        }
    }

    /// Satisfy `need` words in a fresh heap fragment without collecting, keeping the call_memory
    /// accounting of the abandoned heap.
    // Port of erts/emulator/beam/erl_gc.c:500-582 (delay_garbage_collection), OTP-29.1.1.
    pub(crate) fn delay_heap_collection(&mut self, need: usize) {
        if need == 0 {
            return;
        }
        let first_abandon = !self.heap().has_abandoned_heap();
        let used = self.heap().words_since_high_water() as i64;
        self.heap_mut().delay_collection(need);
        if first_abandon
            && crate::proc_create::raw::erts_psd_get::<crate::trace_bp::ProcessBreakpointTrace>(
                self.process().psd(),
                crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
            )
            .is_some()
        {
            crate::trace_bp::adjust_memory_break(self.psd_mut(), used);
        }
    }
}
