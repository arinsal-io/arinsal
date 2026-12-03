//! Port of erts/emulator/beam/erl_gc.c (garbage_collect and setup_rootset), OTP-29.1.1.

use super::*;
use arinsal_term::pflags::{
    F_DELAY_GC, F_DIRTY_CLA, F_DIRTY_GC_HIBERNATE, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC,
};

impl Process {
    // Port of erts/emulator/beam/erl_gc.c:718-748 (set_proc_state_gc), OTP-29.1.1.
    fn set_proc_state_gc(&self, collecting: bool) {
        let state = &self.heap.abi.state;
        if collecting {
            let handover = self.signal_probe().map(|probe| {
                let xstate = probe.proc_xstate();
                (
                    xstate,
                    xstate.fetch_or(arinsal_sched::pxsflg::GC, Ordering::Relaxed),
                )
            });
            state.fetch_or(arinsal_sched::psflg::GC, Ordering::Relaxed);
            if let Some((xstate, flags)) = handover {
                crate::code_ix::reject_code_permissions(self.runtime, xstate, flags);
            }
        } else {
            if let Some(probe) = self.signal_probe() {
                probe
                    .proc_xstate()
                    .fetch_and(!arinsal_sched::pxsflg::GC, Ordering::Relaxed);
            }
            state.fetch_and(!arinsal_sched::psflg::GC, Ordering::Relaxed);
        }
    }

    /// Read an Erlang stack slot relative to `p->stop`.
    // Port of erts/emulator/beam/beam_common.h (E), OTP-29.1.1.
    #[inline]
    pub(crate) fn stack_get(&self, index: usize) -> Option<Term> {
        let term = self.heap.stack_get(index)?;
        arinsal_term::validate::check_if_active(&self.heap, &self.inbox, term, "stack_get");
        Some(term)
    }

    /// `garbage_collect(p, live_hf_end, need, objv, nobj)`: `objv` is the root array the caller
    /// holds (the register array `reg[..live]`, or `c_p->arg_reg` of a process that is not
    /// running), never read back from the process.
    // Port of erts/emulator/beam/erl_gc.c (garbage_collect, erts_garbage_collect), OTP-29.1.1.
    pub(crate) fn collect_roots(
        &mut self,
        live_hf_end: usize,
        objv: arinsal_term::GcRootRange<'_>,
        extra: &mut [Term],
        min_free: usize,
        hibernate: bool,
        fcalls: i32,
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
        let stats = self.collect_roots_inner(live_hf_end, objv, extra, min_free, hibernate, fcalls);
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
        objv: arinsal_term::GcRootRange<'_>,
        extra: &mut [Term],
        min_free: usize,
        hibernate: bool,
        fcalls: i32,
    ) -> arinsal_term::GcStats {
        if crate::xreg_poison_enabled() {
            let terms = objv.terms(&self.heap.abi.def_arg_reg);
            if let Some(register) = terms.iter().position(|term| *term == crate::XREG_POISON) {
                panic!(
                    "xreg poison: GC roots dead register x{register} (live_x={})",
                    terms.len()
                );
            }
        }
        // Port of erts/emulator/beam/erl_gc.c:780-785 (garbage_collect delays when disabled,
        // delayed or exiting), OTP-29.1.1.
        if !hibernate
            && (self.heap.has_flag(F_DISABLE_GC | F_DELAY_GC) || self.erts_c_p_state_exiting())
        {
            return arinsal_term::GcStats {
                reductions: self.delay_garbage_collection(min_free, fcalls),
                ..arinsal_term::GcStats::default()
            };
        }
        if !hibernate && let Some(reds_left) = self.delay_for_dirty_gc(min_free, fcalls) {
            return arinsal_term::GcStats {
                reductions: reds_left,
                ..arinsal_term::GcStats::default()
            };
        }
        // Port of erts/emulator/beam/erl_gc.c:800-937 (garbage_collect switches to GC before
        // collection setup and restores the saved state after the collection), OTP-29.1.1.
        let _msacc = arinsal_sched::erts_msacc_push_and_set_state(arinsal_sched::MsaccState::Gc);
        self.set_proc_state_gc(true);
        // Port of erl_gc.c:2616 (`setup_rootset` with no dictionary and an empty message
        // queue): the stack is scanned in place and `extra` is rooted directly, as in
        // `erts_garbage_collect(p, 0, &result, 1)` after a BIF. Building and rewriting
        // an auxiliary root vector is the on-heap message and dictionary case.
        if !hibernate
            && self.inbox.is_empty()
            && self.sig_cont().is_empty()
            && self.heap.abi.sig_qs.recv_mrk_blk.is_null()
            && self.dictionary.is_none()
            && self.heap.abi.group_leader.is_immed()
            && !self.heap.abi.seq_trace_token.is_pointer()
            // `fvalue` and `ftrace` are roots (erl_gc.c:2678-2690); a BIF that failed before
            // `erts_gc_after_bif_call_lhf` collects keeps its exception there.
            && !matches!(self.heap.abi.exc.fvalue & 3, 1 | 2)
            && !matches!(self.heap.abi.ftrace & 3, 1 | 2)
            && self.apply_inline_len == 0
            && self.persistent_get_all.is_none()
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
            let stats =
                self.heap
                    .collect_live_hf_end(objv, extra, min_free, live_hf_end, &mut self.inbox);
            self.stats.gc.collections += stats.collections;
            self.stats.gc.nanoseconds += stats.nanoseconds;
            crate::natives::erts_debug::after_collection(self, stats.nanoseconds);
            self.set_proc_state_gc(false);
            return stats;
        }
        // Port of erts/emulator/beam/erl_gc.c:790 (`garbage_collect`:
        // `ygen_usage = young_gen_usage(p, &ext_msg_usage)`), OTP-29.1.1: the usage is taken
        // before `trace_gc`, so the words a tracer call leaves in `p->mbuf_sz` do not size the
        // new heap. With an on-heap message queue the collection moves queued message data
        // onto the heap (erl_gc.c:1500-1501 and 1947-1948).
        let on_heap_msgq = !hibernate && self.message_queue_data() == MessageQueueData::OnHeap;
        let message_words = if on_heap_msgq {
            self.inbox.gc_attached_words(self.runtime)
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
            let limit = self.max_heap();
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
                self.set_proc_state_gc(false);
                return arinsal_term::GcStats {
                    reductions: self.delay_garbage_collection(min_free, fcalls),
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
        roots.push_range(objv);
        roots.push(extra);
        crate::receive::raw::put_recv_marker_refs(self.heap.abi.sig_qs.recv_mrk_blk, &mut roots);
        if let Some(dictionary) = self.dictionary.as_mut() {
            roots.push(dictionary.buckets_mut());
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
        if let Some(state) = self.persistent_get_all.as_mut() {
            roots.push_term(&mut state.result);
        }
        // Port of erts/emulator/beam/erl_gc.c (setup_rootset: `&p->seq_trace_token`),
        // OTP-29.1.1.
        let mut seq_trace_token = self.heap.abi.seq_trace_token;
        if seq_trace_token.is_pointer() {
            roots.push_term(&mut seq_trace_token);
        }
        let mut group_leader = self.heap.abi.group_leader;
        if !group_leader.is_immed() {
            // Port of erts/emulator/beam/erl_gc.c:2661 (setup_rootset), OTP-29.1.1.
            roots.push_term(&mut group_leader);
        }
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
        self.heap.abi.group_leader = group_leader;
        self.heap.abi.seq_trace_token = seq_trace_token;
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
        self.set_proc_state_gc(false);
        stats
    }

    /// Hand a potentially long collection to a dirty CPU scheduler: satisfy `need` without
    /// collecting. Returns the reductions left in the slice when the collection was delayed:
    /// the caller bumps FCALLS by them, so the process leaves its scheduler at its next
    /// reduction check (`i_test_yield`, a light BIF entry, a call).
    // Port of erts/emulator/beam/erl_gc.c:780-792 (garbage_collect), 688-715
    // (check_for_possibly_long_gc) and 500-603 (delay_garbage_collection), OTP-29.1.1.
    fn delay_for_dirty_gc(&mut self, need: usize, fcalls: i32) -> Option<u32> {
        // A dirty scheduler collects in place.
        if arinsal_sched::current_scheduler_type().is_dirty() {
            return None;
        }
        let size = self.young_gen_usage();
        let major = self.heap.collection_is_major();
        if self.check_for_possibly_long_gc(size, major) {
            return Some(self.delay_garbage_collection(need, fcalls));
        }
        if !major
            && self.heap.minor_falls_back_to_major()
            && self.check_for_possibly_long_gc(size, true)
        {
            let traced = self
                .self_pid()
                .filter(|&pid| crate::trace::flags(self, pid) & crate::trace::GC != 0);
            if let Some(pid) = traced {
                self.trace_gc(pid, "gc_minor_start", need);
                self.trace_gc(pid, "gc_minor_end", 0);
            }
            return Some(self.delay_garbage_collection(need, fcalls));
        }
        None
    }

    // Port of erts/emulator/beam/erl_gc.c:606 (young_gen_usage), OTP-29.1.1.
    fn young_gen_usage(&mut self) -> usize {
        let msg_words = if self.message_queue_data() == MessageQueueData::OnHeap {
            self.inbox.gc_attached_words(self.runtime)
        } else {
            0
        };
        self.heap.young_gen_usage() + msg_words
    }

    // Port of erts/emulator/beam/erl_gc.c:688 (check_for_possibly_long_gc), OTP-29.1.1.
    fn check_for_possibly_long_gc(&mut self, young_words: usize, major: bool) -> bool {
        // erl_gc.h:26 (ERTS_POTENTIALLY_LONG_GC_HSIZE).
        const DEFAULT_LIMIT: usize = 128 * 1024;
        const ERTS_LONG_GC_MAX_NMSIGS: usize = 1000;
        #[cfg(debug_assertions)]
        let limit = std::env::var("ARINSAL_TEST_LONG_GC_HSIZE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_LIMIT);
        #[cfg(not(debug_assertions))]
        let limit = DEFAULT_LIMIT;
        let mut size = young_words + self.heap.stack_words();
        if major {
            size += self.heap.old_used_words();
        }
        if size < limit {
            if self.message_queue_data() != MessageQueueData::OnHeap {
                return false;
            }
            if let Some(len) = self
                .sig_cont()
                .private_queue_len(limit - size, ERTS_LONG_GC_MAX_NMSIGS)
                && size + len < limit
            {
                return false;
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
        true
    }

    /// Prepare a literal collection, returning whether it was sent to the dirty scheduler.
    // Port of erts/emulator/beam/erl_gc.c:1155-1188 (erts_garbage_collect_literals), OTP-29.1.1.
    pub(crate) fn prepare_literal_gc(&mut self, literal_words: usize, hibernated: bool) -> bool {
        self.heap.request_full_sweep();
        crate::proc_create::raw::fetch_outer_queue_for_gc(self);
        if arinsal_sched::current_scheduler_type().is_dirty() {
            self.heap.set_flag(F_DIRTY_CLA, false);
            return false;
        }
        let young_words = self.young_gen_usage();
        let size = if hibernated {
            2 * literal_words + 3 * young_words
        } else {
            literal_words + 2 * young_words
        };
        let deferred = self.check_for_possibly_long_gc(size, true);
        if deferred {
            self.heap.set_flag(F_DIRTY_CLA, true);
        }
        deferred
    }

    /// Delay collection, satisfying any allocation and returning its reduction cost.
    // Port of erts/emulator/beam/erl_gc.c:500-602 (delay_garbage_collection),
    // OTP-29.1.1.
    fn delay_garbage_collection(&mut self, need: usize, fcalls: i32) -> u32 {
        if need != 0 {
            self.delay_heap_collection(need);
        } else if !self.heap.has_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            return 1;
        }
        self.heap.set_force_gc(true);
        let reds_left = fcalls.max(0);
        if reds_left > ABANDON_HEAP_COST {
            self.add_sched_virtual_reds((reds_left - ABANDON_HEAP_COST) as u32);
        }
        reds_left as u32
    }

    /// Run the collection a normal scheduler delayed, on the dirty CPU scheduler.
    // Port of erts/emulator/beam/erl_process.c:11196-11201 (erts_execute_dirty_system_task),
    // OTP-29.1.1: the roots are the `arity` registers the process was scheduled out with.
    pub(crate) fn run_dirty_gc(c_p: &mut CP<'_>) {
        use crate::proc_create::raw;

        let flags = raw::process_flags(c_p);
        if flags & (F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) == 0 {
            return;
        }
        if flags & F_DIRTY_MAJOR_GC != 0 {
            // F_NEED_FULLSWEEP.
            *raw::process_flags_mut(c_p) |= arinsal_term::pflags::F_NEED_FULLSWEEP;
        }
        let live = usize::from(raw::saved_arity(c_p));
        let process = c_p.as_ptr();
        raw::verify_dirty_gc_roots(process, live, "before dirty GC");
        raw::collect_arg_reg(process, live);
        raw::verify_dirty_gc_roots(process, live, "after dirty GC");
    }

    // Port of erts/emulator/beam/beam_bif_load.c:1149 (check_process_code), OTP-29.1.1.
    // A process is checked by its code address (`rp->i`) and the native continuation pointers
    // on its stack.
    pub(crate) fn references_code(&mut self, in_native: impl Fn(usize) -> bool) -> bool {
        // Port of beam_bif_load.c:1164 (`ErtsInArea(rp->i, mod_start, mod_size)`), OTP-29.1.1.
        if self.native_pc().is_some_and(&in_native) {
            return true;
        }
        for index in 0..self.heap.stack_words() {
            let Some(term) = self.stack_get(index) else {
                continue;
            };
            let word = term.tagged_word() as usize;
            if in_native(word) {
                return true;
            }
            // A return or exception trace frame names its traced function by `make_cp(&mfa)`
            // (beam_bp.c:1253); `function_pc` is the entry that follows that MFA.
            if let Some((crate::trace::TraceFrame::Return { function_pc, .. }, _)) =
                crate::trace::trace_frame_at(self, index)
                && in_native(function_pc)
            {
                return true;
            }
        }
        // Port of erts/emulator/beam/beam_bif_load.c:1186-1214 (check_process_code), OTP-29.1.1.
        // Reached only when `i`, the native function and the stack do not use this module.
        // A saved exception dump that names the module is discarded; the process is still
        // not using the code, so the check returns false and a later purge may free it.
        self.discard_ftrace_in_code(&in_native);
        false
    }

    /// Drop `freason`, `fvalue` and `ftrace` when the saved stacktrace names `module`.
    // Port of erts/emulator/beam/beam_bif_load.c:1191-1213 (check_process_code), OTP-29.1.1.
    fn discard_ftrace_in_code(&mut self, in_native: &impl Fn(usize) -> bool) {
        let word = self.heap.abi.ftrace;
        // erts compares with `NIL`. This ABI stores "no trace" as 0 (every other clear of
        // the slot); `NIL` is `0x3b` and would pass the `!= 0` tests that stand in for `!= NIL`.
        if word == 0 || word == Term::NIL.tagged_word() {
            return;
        }
        let term = crate::native_hooks::from_raw(word);
        if !crate::stacktrace::saved_trace_names_code(term, in_native) {
            return;
        }
        self.heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        self.heap.abi.exc.fvalue = 0;
        self.heap.abi.ftrace = 0;
    }
}
