//! Port of erts/emulator/beam/erl_gc.c and erl_process.c, OTP-29.1.1.

use super::*;
use arinsal_term::Incoming;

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
    pub(crate) fn bump_gc_reds(&mut self, cost: i32) {
        crate::natives::bif::bump_reds(self, cost);
    }

    /// Emit a `garbage_collection` trace event with the GC info list and `{wordsize, Size}`.
    /// Port of erts/emulator/beam/erl_trace.c:1439 (`trace_gc`), OTP-29.1.1.
    pub(super) fn trace_gc(&mut self, tag: arinsal_term::Atom, size: usize) {
        // `erts_alloc(ERTS_ALC_T_TMP, (sz + 3 + 2) * sizeof(Eterm))`: the info list and the
        // `{wordsize, Size}` row it is consed onto. The block returns to the temp allocator
        // when `temp` drops, after the tracer message was copied, and stays readable: the
        // dead trace tuple on the tracee's heap fragment still points at it.
        let words = crate::natives::proc::process_gc_info_words(self.process(), 0, 0) + 3 + 2;
        let mut temp = arinsal_term::TemporaryTermBuffer::new(words);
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
        min_free: usize,
    ) -> arinsal_term::GcStats {
        crate::proc_create::raw::fetch_outer_queue_for_gc(self.as_ptr());
        let fcalls = self.heap().abi.fcalls;
        self.garbage_collect(
            live_hf_end,
            arinsal_term::GcRootRange::from_slice(objv),
            min_free,
            fcalls,
            0,
            Incoming::default(),
        )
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
            need,
            fcalls,
            0,
            Incoming::default(),
        );
        stats.reductions.min(fcalls)
    }

    /// `erts_garbage_collect(p, need, objv, nobj)`: collect (or delay the collection) so
    /// that `need` words fit, with `objv` as roots, and bump the reductions it costs.
    // Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(crate) fn erts_garbage_collect(&mut self, need: usize, objv: &mut [Term]) {
        let stats = self.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, objv, need);
        if stats.reductions != 0 {
            self.bump_gc_reds(stats.reductions);
        }
    }

    /// Collect for a BIF that is going to copy `incoming` to the heap and has found no room for it,
    /// instead of after it (docs/runtime/ets-collect-first.md): the block becomes as large, and the
    /// `max_heap_size` limit is reached, as if the BIF had copied to a heap fragment. False if there
    /// was no collection: it is delayed, or the process was killed.
    // Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect), OTP-29.1.1, as
    // erl_process_dict.c (pd_hash_put: `HeapWordsLeft(p) < needed`) calls it.
    pub(crate) fn erts_garbage_collect_for_copy(&mut self, incoming: Incoming) -> bool {
        crate::proc_create::raw::fetch_outer_queue_for_gc(self.as_ptr());
        let fcalls = self.heap().abi.fcalls;
        self.heap_mut().abi.off_heap.overhead += incoming.binaries;
        let stats = self.garbage_collect(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            arinsal_term::GcRootRange::from_slice(&mut []),
            0,
            fcalls,
            0,
            incoming,
        );
        // The copy counts them.
        self.heap_mut().abi.off_heap.overhead -= incoming.binaries;
        self.bump_gc_reds(stats.reductions);
        stats.collections != 0
    }

    /// What has been copied to the heap since `erts_garbage_collect_for_copy` was moved there by
    /// that collection in OTP: it is counted by call_memory, and the next minor collection tenures
    /// it.
    // Port of erts/emulator/beam/erl_gc.c (garbage_collect: erts_adjust_memory_break; do_minor and
    // major_collection: `HIGH_WATER(p) = HEAP_TOP(p)`), OTP-29.1.1.
    pub(crate) fn copied_by_collection(&mut self) {
        if crate::proc_create::raw::erts_psd_get::<crate::trace_bp::ProcessBreakpointTrace>(
            self.process().psd(),
            crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
        )
        .is_some()
        {
            let copied = self.heap().words_since_high_water() as i64;
            crate::trace_bp::adjust_memory_break(self.psd_mut(), copied);
        }
        self.heap_mut().raise_high_water();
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

/// Whether a BIF that copies `incoming` to a full heap collects before it
/// (docs/runtime/ets-collect-first.md): if in OTP the code after the BIF would collect it from a
/// heap fragment. Then the process collects as often as in OTP and pays as much. When the collection
/// is disabled or already waits, that code decides here too.
// Conditions of erts/emulator/beam/erl_gc.c (garbage_collect) and erl_gc.h (ERTS_IS_GC_DESIRED),
// OTP-29.1.1.
pub(crate) fn collects_for_copy(heap: &ProcessHeap, incoming: Incoming) -> bool {
    use arinsal_term::pflags::{
        F_DELAY_GC, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC, F_FORCE_GC,
    };
    (heap.fragments_gc_due(incoming.words)
        || heap.abi.off_heap.overhead + incoming.binaries > heap.abi.bin_vheap_sz)
        && !heap
            .has_flag(F_DISABLE_GC | F_DELAY_GC | F_FORCE_GC | F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC)
}
