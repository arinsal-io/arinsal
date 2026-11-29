//! Port of erts/emulator/beam/erl_gc.c (garbage_collect and setup_rootset), OTP-29.1.1.

use super::*;
use arinsal_term::pflags::{
    F_DELAY_GC, F_DIRTY_GC_HIBERNATE, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC,
};

impl Process {
    /// `garbage_collect(p, live_hf_end, need, objv, nobj)`: `objv` is the root array the caller
    /// holds (the register array `reg[..live]`, or `c_p->arg_reg` of a process that is not
    /// running), never read back from the process.
    // Port of erts/emulator/beam/erl_gc.c (garbage_collect, erts_garbage_collect), OTP-29.1.1.
    pub(super) fn collect_roots(
        &mut self,
        live_hf_end: usize,
        objv: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
        hibernate: bool,
    ) -> arinsal_term::GcStats {
        // Port of erts/emulator/beam/erl_gc.c:1022-1023 (garbage_collect_hibernate),
        // OTP-29.1.1: a dirty hibernation subsumes the pending collections.
        let dirty = arinsal_sched::current_scheduler_type().is_dirty();
        if hibernate && dirty {
            self.heap.set_flag(
                F_DIRTY_GC_HIBERNATE | F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC,
                false,
            );
        }
        let stats = self.collect_roots_inner(live_hf_end, objv, extra, min_free, hibernate);
        // Port of erts/emulator/beam/erl_gc.c:851-864 (garbage_collect), OTP-29.1.1.
        if dirty {
            if stats.major_collections != 0 {
                self.heap
                    .set_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC, false);
            } else if stats.minor_collections != 0 {
                self.heap.set_flag(F_DIRTY_MINOR_GC, false);
            }
        }
        // A collection moves the young heap. erts keeps HTOP, STOP, HEAP and HEND as the
        // process's own fields, so they are right the moment the collector returns; here the
        // ABI prefix is a copy, and every path that returns to native code after a collection
        // (success, error or trap alike) must find the new heap in it.
        stats
    }

    fn collect_roots_inner(
        &mut self,
        live_hf_end: usize,
        objv: &mut [Term],
        extra: &mut [Term],
        min_free: usize,
        hibernate: bool,
    ) -> arinsal_term::GcStats {
        if crate::xreg_poison_enabled()
            && let Some(register) = objv.iter().position(|term| *term == crate::XREG_POISON)
        {
            panic!(
                "xreg poison: GC roots dead register x{register} (live_x={})",
                objv.len()
            );
        }
        // Port of erts/emulator/beam/erl_gc.c:780-785 (garbage_collect delays when disabled,
        // delayed or exiting), OTP-29.1.1.
        if !hibernate
            && (self.heap.has_flag(F_DISABLE_GC | F_DELAY_GC) || self.erts_c_p_state_exiting())
        {
            self.heap.delay_collection(min_free);
            return arinsal_term::GcStats::default();
        }
        if !hibernate && let Some(reds_left) = self.delay_for_dirty_gc(min_free) {
            return arinsal_term::GcStats {
                reductions: reds_left,
                ..arinsal_term::GcStats::default()
            };
        }
        // Port of erts/emulator/beam/erl_gc.c:800-937 (garbage_collect switches to GC before
        // collection setup and restores the saved state after the collection), OTP-29.1.1.
        let _msacc = arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::Gc);
        // An on-heap message installed while this process was queued lives only in
        // the outer signal queue until this fetch. Scanning without it would
        // reclaim that term. Hibernate fetches too (erl_gc.c:1016).
        self.fetch_outer_queue_for_gc();
        // Port of erl_gc.c:2616 (`setup_rootset` with no dictionary and an empty message
        // queue): the stack is scanned in place and `extra` is rooted directly, as in
        // `erts_garbage_collect(p, 0, &result, 1)` after a BIF. Building and rewriting
        // an auxiliary root vector is the on-heap message and dictionary case.
        if !hibernate
            && self.inbox.is_empty()
            && self.sig_cont().is_empty()
            && self.heap.abi.sig_qs.recv_mrk_blk.is_null()
            && self.dictionary.is_none()
            && !self.seq_token_root.is_pointer()
            // `fvalue` and `ftrace` are roots (erl_gc.c:2678-2690); a BIF that failed before
            // `erts_gc_after_bif_call_lhf` collects keeps its exception there.
            && !matches!(self.heap.abi.exc.fvalue & 3, 1 | 2)
            && !matches!(self.heap.abi.ftrace & 3, 1 | 2)
            && self.apply_inline_len == 0
            && self.cold.as_ref().is_none_or(|cold| {
                cold.persistent_get_all.is_none()
                    && cold.apply_roots.is_empty()
            })
            && crate::proc_create::raw::erts_psd_get::<crate::erl_nfunc_sched::NativeFuncBox>(
                &self.psd,
                crate::proc_create::raw::ERTS_PSD_NFUNC_TRAP_WRAPPER,
            )
            .is_none_or(|nep| nep.get().argc <= 0)
            && crate::proc_create::raw::erts_psd_get::<Vec<crate::trace_bp::ProcBpTrace>>(
                &self.psd,
                crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
            )
            .is_none_or(Vec::is_empty)
            && !self.max_heap_limited()
            && self
                .self_pid()
                .is_none_or(|pid| crate::trace::flags(self, pid) & crate::trace::GC == 0)
        {
            // Port of erts/emulator/beam/erl_gc.c:800-937 (garbage_collect enters GC before
            // minor_collection / major_collection and restores the saved state), OTP-29.1.1.
            let _msacc =
                arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::Gc);
            let stats = self
                .heap
                .collect_live_hf_end(objv, extra, min_free, live_hf_end);
            self.stats.gc.collections += stats.collections;
            self.stats.gc.nanoseconds += stats.nanoseconds;
            crate::natives::erts_debug::after_collection(self, stats.nanoseconds);
            return stats;
        }
        crate::seq_trace::sync_epoch(self);
        // Port of erts/emulator/beam/erl_gc.c:790 (`garbage_collect`:
        // `ygen_usage = young_gen_usage(p, &ext_msg_usage)`), OTP-29.1.1: the usage is taken
        // before `trace_gc`, so the words a tracer call leaves in `p->mbuf_sz` do not size the
        // new heap. With an on-heap message queue the collection moves queued message data
        // onto the heap (erl_gc.c:1500-1501 and 1947-1948).
        let on_heap_msgq = !hibernate && self.message_queue_data() == MessageQueueData::OnHeap;
        let scan_sigq_roots = self.gc_must_fetch_signals();
        let message_words = if on_heap_msgq {
            arinsal_term::GcMessageQueue::attached_words(&self.inbox)
        } else {
            0
        };
        let ygen_usage = self.heap.young_gen_usage() + message_words;
        // Port of erts/emulator/beam/erl_gc.c:832-901 (`trace_gc` around minor/major collections), OTP-29.1.1.
        let traced = self
            .self_pid()
            .filter(|&pid| crate::trace::flags(self, pid) & crate::trace::GC != 0);
        if let Some(pid) = traced
            && self.heap.minor_falls_back_to_major()
        {
            // erts traces the minor attempt that returned -1 before the major collection.
            self.trace_gc(pid, "gc_minor_start", min_free);
            self.trace_gc(pid, "gc_minor_end", 0);
        }
        let end_tag = if self.heap.collection_is_major() || self.heap.minor_falls_back_to_major() {
            "gc_major_end"
        } else {
            "gc_minor_end"
        };
        if let Some(pid) = traced {
            let start_tag = if end_tag == "gc_major_end" {
                "gc_major_start"
            } else {
                "gc_minor_start"
            };
            self.trace_gc(pid, start_tag, min_free);
        }
        // Port of erts/emulator/beam/erl_gc.c:823-825 (garbage_collect), OTP-29.1.1: the words
        // allocated so far stay counted by call_memory after the collection resets the heap.
        if crate::proc_create::raw::erts_psd_get::<Vec<crate::trace_bp::ProcBpTrace>>(
            &self.psd,
            crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
        )
        .is_some_and(|entries| !entries.is_empty())
        {
            let allocated = self.allocated_words(0);
            crate::trace_bp::adjust_memory_break(self, allocated);
        }
        if self.max_heap_limited() {
            if hibernate {
                self.heap.request_full_sweep();
            }
            let limit = self
                .cold
                .as_ref()
                .expect("limited heap has cold data")
                .max_heap;
            let off_heap_words = if limit.include_shared_binaries {
                self.heap.max_heap_off_heap_words()
            } else {
                0
            };
            let checks = self.heap.max_heap_collection_checks(min_free, ygen_usage);
            let exceeded = [Some(checks.0), checks.1]
                .into_iter()
                .flatten()
                .find(|check| {
                    (check.total_heap_size as u64).saturating_add(off_heap_words) > limit.size
                });
            // Port of erts/emulator/beam/erl_gc.c:1454-1457 / 1903-1906 (minor_collection /
            // major_collection: `has_reached_max_heap_size` + `reached_max_heap_size` return
            // -2) and 870-886 (garbage_collect: `reds == -2`), OTP-29.1.1: a process configured
            // to be killed is made exiting and its collection delayed; it leaves through
            // `do_schedule` and terminates at `beam_exit`.
            if let Some(check) = exceeded
                && reached_max_heap_size(self, limit, check)
            {
                self.erts_set_self_exiting_c_p(Term::atom(arinsal_term::atoms::KILLED));
                self.delay_heap_collection(min_free);
                return arinsal_term::GcStats {
                    reductions: self.delay_garbage_collection_reds(),
                    ..arinsal_term::GcStats::default()
                };
            }
        }
        // Port of erts/emulator/beam/erl_gc.c:2616 (`setup_rootset`), OTP-29.1.1:
        // descriptors refer to live term slots; collection rewrites those slots in place.
        // `fvalue` and `ftrace` are roots when they hold a heap pointer.
        // Port of erts/emulator/beam/erl_gc.c:2678-2690 (`setup_rootset`), OTP-29.1.1.
        let mut exc_roots = [
            crate::native_hooks::from_raw(self.heap.abi.exc.fvalue),
            crate::native_hooks::from_raw(self.heap.abi.ftrace),
        ];
        let exc_heap = |word: u64| matches!(word & 3, 1 | 2);
        let exc_rooted = [
            exc_heap(self.heap.abi.exc.fvalue),
            exc_heap(self.heap.abi.ftrace),
        ];
        let mut roots = arinsal_term::GcRootSet::new();
        for (root, rooted) in exc_roots.iter_mut().zip(exc_rooted) {
            if rooted {
                roots.push_term(root);
            }
        }
        roots.push(objv);
        roots.push(extra);
        crate::receive::raw::put_recv_marker_refs(self.heap.abi.sig_qs.recv_mrk_blk, &mut roots);
        if let Some(dictionary) = self.dictionary.as_mut() {
            dictionary.append_gc_root_slots(&mut roots);
        }
        let inline_len = usize::from(self.apply_inline_len);
        roots.push(&mut self.apply_inline[..inline_len]);
        if let Some(argv) = crate::erl_nfunc_sched::erts_setup_nfunc_rootset(
            crate::proc_create::raw::erts_psd_get_mut(
                &mut self.psd,
                crate::proc_create::raw::ERTS_PSD_NFUNC_TRAP_WRAPPER,
            ),
        ) {
            roots.push(argv);
        }
        if let Some(cold) = self.cold.as_deref_mut() {
            if let Some(state) = cold.persistent_get_all.as_mut() {
                roots.push_term(&mut state.result);
            }
            roots.push(&mut cold.apply_roots);
        }
        if scan_sigq_roots {
            let sig_cont = arinsal_sched::SigCont::<arinsal_sched::Event<Message>>::new(
                &mut self.heap.abi.sig_qs,
                &mut self.sig_cont,
            );
            for event in sig_cont.into_iter_mut() {
                if let Some(message) = Self::sig_cont_message_mut(&mut event.payload) {
                    message.append_heap_roots_mut(&mut roots);
                }
            }
        }
        roots.push_term(&mut self.seq_token_root);
        let mut extra_rootset = arinsal_term::GcRootSet::new();
        let stats = if hibernate {
            self.heap.collect_hibernate_root_slots(
                &mut roots,
                &mut extra_rootset,
                &mut self.inbox,
                ygen_usage,
            )
        } else {
            self.heap.collect_with_root_slots(
                &mut roots,
                &mut extra_rootset,
                min_free,
                &mut self.inbox,
                on_heap_msgq,
                (live_hf_end, ygen_usage),
            )
        };
        drop((roots, extra_rootset));
        if exc_rooted[0] {
            self.heap.abi.exc.fvalue = exc_roots[0].tagged_word();
        }
        if exc_rooted[1] {
            self.heap.abi.ftrace = exc_roots[1].tagged_word();
        }
        if let Some(pid) = traced {
            self.trace_gc(pid, end_tag, stats.words_reclaimed as usize);
        }
        self.stats.gc.collections += stats.collections;
        self.stats.gc.nanoseconds += stats.nanoseconds;
        crate::natives::erts_debug::after_collection(self, stats.nanoseconds);
        stats
    }

    /// Hand a potentially long collection to a dirty CPU scheduler: satisfy `need` without
    /// collecting. Returns the reductions left in the slice when the collection was delayed:
    /// the caller bumps FCALLS by them, so the process leaves its scheduler at its next
    /// reduction check (`i_test_yield`, a light BIF entry, a call).
    // Port of erts/emulator/beam/erl_gc.c:780-792 (garbage_collect), 688-715
    // (check_for_possibly_long_gc) and 500-603 (delay_garbage_collection), OTP-29.1.1.
    fn delay_for_dirty_gc(&mut self, need: usize) -> Option<u32> {
        // A dirty scheduler collects in place.
        if arinsal_sched::current_scheduler_type().is_dirty() {
            return None;
        }
        // erl_gc.h:26 (ERTS_POTENTIALLY_LONG_GC_HSIZE).
        const DEFAULT_LIMIT: usize = 128 * 1024;
        // Debug builds take `ARINSAL_TEST_LONG_GC_HSIZE` so that tests reach the dirty
        // collection path with small heaps.
        #[cfg(debug_assertions)]
        let long_gc_hsize: usize = std::env::var("ARINSAL_TEST_LONG_GC_HSIZE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_LIMIT);
        #[cfg(not(debug_assertions))]
        let long_gc_hsize: usize = DEFAULT_LIMIT;
        // erl_gc.c:606-644 (young_gen_usage) counts the data still attached to queued
        // messages with an on-heap queue, and check_for_possibly_long_gc (erl_gc.c:704-710)
        // adds one word per private-queue message.
        let (msg_words, msg_len) = if self.message_queue_data() == MessageQueueData::OnHeap {
            (
                arinsal_term::GcMessageQueue::attached_words(&self.inbox),
                self.inbox.len(),
            )
        } else {
            (0, 0)
        };
        let mut size = self
            .heap
            .young_gen_usage()
            .saturating_add(msg_words)
            .saturating_add(self.heap.stack_words());
        // The old generation only counts for a major collection, so a young generation
        // plus old heap below the limit is below it whichever collection runs.
        if size
            .saturating_add(self.heap.old_used_words())
            .saturating_add(msg_len)
            < long_gc_hsize
        {
            return None;
        }
        // A collection that starts as minor is checked on its young generation alone. If
        // that is already long, the dirty scheduler runs the minor attempt and any major
        // collection it falls back to. Otherwise the minor attempt runs here, and a minor
        // that cannot tenure is checked again as a major collection.
        let counted_major = self.heap.collection_is_major();
        let minor_is_long = !counted_major && size.saturating_add(msg_len) >= long_gc_hsize;
        let failed_minor =
            !counted_major && !minor_is_long && self.heap.minor_falls_back_to_major();
        let major = counted_major || failed_minor;
        if major {
            size = size.saturating_add(self.heap.old_used_words());
        }
        if size.saturating_add(msg_len) < long_gc_hsize {
            return None;
        }
        if failed_minor {
            let traced = self
                .self_pid()
                .filter(|&pid| crate::trace::flags(self, pid) & crate::trace::GC != 0);
            if let Some(pid) = traced {
                self.trace_gc(pid, "gc_minor_start", need);
                self.trace_gc(pid, "gc_minor_end", 0);
            }
        }
        let flag = if major {
            F_DIRTY_MAJOR_GC
        } else {
            F_DIRTY_MINOR_GC
        };
        self.heap.set_flag(flag, true);
        // erts_schedule_dirty_sys_execution publishes the work directly in p->state; schedule-out
        // will route the process from that bit to a dirty CPU scheduler.
        crate::natives::nif::schedule_dirty_sys_execution(self);
        self.delay_heap_collection(need);
        Some(self.delay_garbage_collection_reds())
    }

    /// The end of a delayed collection: the remaining reductions are returned for the
    /// caller's BUMP_REDS, and all but ERTS_ABANDON_HEAP_COST of them are not the process's
    /// own work.
    // Port of erts/emulator/beam/erl_gc.c:584-602 (delay_garbage_collection: force_reschedule),
    // OTP-29.1.1.
    fn delay_garbage_collection_reds(&mut self) -> u32 {
        let reds_left = self.heap.abi.fcalls.max(0);
        if reds_left > ABANDON_HEAP_COST {
            self.add_sched_virtual_reds((reds_left - ABANDON_HEAP_COST) as u32);
        }
        reds_left as u32
    }

    /// Run the collection a normal scheduler delayed, on the dirty CPU scheduler.
    // Port of erts/emulator/beam/erl_process.c:11196-11201 (erts_execute_dirty_system_task),
    // OTP-29.1.1: the roots are the `arity` registers the process was scheduled out with.
    pub(super) fn run_dirty_gc(&mut self) {
        if !self.heap.has_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            return;
        }
        if self.heap.has_flag(F_DIRTY_MAJOR_GC) {
            // F_NEED_FULLSWEEP.
            self.heap.request_full_sweep();
        }
        let live = switched_out_live(self);
        self.verify_dirty_gc_roots(live, "before dirty GC");
        self.collect_arg_reg(live, &mut [], 0);
        self.verify_dirty_gc_roots(live, "after dirty GC");
    }

    /// Check the roots presented to a dirty system task when validation is enabled.
    #[cfg(debug_assertions)]
    pub(crate) fn verify_dirty_gc_roots(&self, live: usize, when: &str) {
        if !arinsal_term::validate::active() {
            return;
        }
        let roots: Vec<Term> = self.arg_reg()[..live.min(self.arg_reg().len())].to_vec();
        arinsal_term::validate::check_roots_if_active(&self.heap, &roots, &[], when);
    }

    #[cfg(not(debug_assertions))]
    #[inline(always)]
    pub(crate) fn verify_dirty_gc_roots(&self, _live: usize, _when: &str) {}

    // Port of erts/emulator/beam/beam_bif_load.c:1149 (check_process_code), OTP-29.1.1.
    // A process is checked by its code address (`rp->i`) and the native continuation pointers
    // on its stack.
    pub(crate) fn references_code(
        &mut self,
        module: usize,
        in_native: impl Fn(usize) -> bool,
    ) -> bool {
        // Port of beam_bif_load.c:1164 (`ErtsInArea(rp->i, mod_start, mod_size)`), OTP-29.1.1.
        if self.native_pc().is_some_and(&in_native) {
            return true;
        }
        for index in 0..self.heap.stack_words() {
            let Some(term) = self.heap.stack_get(index) else {
                continue;
            };
            let word = term.tagged_word() as usize;
            if in_native(word) {
                return true;
            }
            // A return or exception trace frame names its traced function by `make_cp(&mfa)`
            // (beam_bp.c:1253); `function_pc` is the entry that follows that MFA.
            if let Some((crate::trace::TraceFrame::Return { function_pc, .. }, _)) =
                crate::trace::trace_frame_at(&self.heap, index)
                && in_native(function_pc)
            {
                return true;
            }
        }
        // Port of erts/emulator/beam/beam_bif_load.c:1186-1214 (check_process_code), OTP-29.1.1.
        // Reached only when `i`, the native function and the stack do not use this module.
        // A saved exception dump that names the module is discarded; the process is still
        // not using the code, so the check returns false and a later purge may free it.
        self.discard_ftrace_in_code(module, &in_native);
        false
    }

    /// Drop `freason`, `fvalue` and `ftrace` when the saved stacktrace names `module`.
    // Port of erts/emulator/beam/beam_bif_load.c:1191-1213 (check_process_code), OTP-29.1.1.
    fn discard_ftrace_in_code(&mut self, module: usize, in_native: &impl Fn(usize) -> bool) {
        let word = self.heap.abi.ftrace;
        // erts compares with `NIL`. This ABI stores "no trace" as 0 (every other clear of
        // the slot); `NIL` is `0x3b` and would pass the `!= 0` tests that stand in for `!= NIL`.
        if word == 0 || word == Term::NIL.tagged_word() {
            return;
        }
        let term = crate::native_hooks::from_raw(word);
        if !crate::stacktrace::saved_trace_names_code(term, module, in_native) {
            return;
        }
        self.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        self.heap.abi.exc.fvalue = 0;
        self.heap.abi.ftrace = 0;
    }
}
