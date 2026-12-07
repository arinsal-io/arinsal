//! Port of erts/emulator/beam/erl_gc.c (garbage_collect and setup_rootset), OTP-29.1.1.

use super::*;
use arinsal_term::pflags::{
    F_DELAY_GC, F_DIRTY_GC_HIBERNATE, F_DIRTY_MAJOR_GC, F_DIRTY_MINOR_GC, F_DISABLE_GC,
};

impl Process {
    /// Read an Erlang stack slot relative to `p->stop`.
    // Port of erts/emulator/beam/beam_common.h (E), OTP-29.1.1.
    #[inline]
    pub(crate) fn stack_get(&self, index: usize) -> Option<Term> {
        let term = self.heap.stack_get(index)?;
        arinsal_term::validate::check_if_active(&self.heap, term, "stack_get");
        Some(term)
    }
}

impl CP<'_> {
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
        let dirty = crate::current_scheduler_type().is_dirty();
        if hibernate && dirty {
            self.heap_mut().set_flag(
                F_DIRTY_GC_HIBERNATE | F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC,
                false,
            );
        }
        let stats = self.collect_roots_inner(live_hf_end, objv, extra, min_free, hibernate, fcalls);
        // Port of erts/emulator/beam/erl_gc.c:851-864 (garbage_collect), OTP-29.1.1.
        if dirty {
            if stats.major_collections != 0 {
                self.heap_mut()
                    .set_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC, false);
            } else if stats.minor_collections != 0 {
                self.heap_mut().set_flag(F_DIRTY_MINOR_GC, false);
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
            let terms = objv.terms(&self.heap().abi.def_arg_reg);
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
            && (self.heap().has_flag(F_DISABLE_GC | F_DELAY_GC)
                || self.process().erts_c_p_state_exiting())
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
        let _msacc = crate::erts_msacc_push_and_set_state(crate::MsaccState::Gc);
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), true);
        // Port of erts/emulator/beam/erl_gc.c:790 (`garbage_collect`:
        // `ygen_usage = young_gen_usage(p, &ext_msg_usage)`), OTP-29.1.1: the usage is taken
        // before `trace_gc`, so the words a tracer call leaves in `p->mbuf_sz` do not size the
        // new heap. With `FS_ON_HEAP_MSGQ` it counts the attached data of the queued messages
        // (erl_gc.c:616), which the collection moves onto the heap (erl_gc.c:1500-1501 and
        // 1947-1948).
        let on_heap_msgq = !hibernate
            && self.heap().abi.sig_qs.flags & arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ
                != 0;
        let message_words = if on_heap_msgq {
            MessageQueue::new(&mut self.heap_mut().abi.sig_qs).gc_attached_words()
        } else {
            0
        };
        let ygen_usage = self.heap().young_gen_usage() + message_words;
        // Port of erts/emulator/beam/erl_gc.c:832-901 (`trace_gc` around minor/major collections), OTP-29.1.1.
        let traced = self
            .process()
            .self_pid()
            .filter(|&pid| crate::trace::flags(self.process(), pid) & crate::trace::GC != 0);
        if traced.is_some() && self.heap().minor_falls_back_to_major() {
            // erts traces the minor attempt that returned -1 before the major collection.
            self.trace_gc(arinsal_term::atoms::GC_MINOR_START, min_free);
            self.trace_gc(arinsal_term::atoms::GC_MINOR_END, 0);
        }
        let end_tag =
            if self.heap().collection_is_major() || self.heap().minor_falls_back_to_major() {
                arinsal_term::atoms::GC_MAJOR_END
            } else {
                arinsal_term::atoms::GC_MINOR_END
            };
        if traced.is_some() {
            let start_tag = if end_tag == arinsal_term::atoms::GC_MAJOR_END {
                arinsal_term::atoms::GC_MAJOR_START
            } else {
                arinsal_term::atoms::GC_MINOR_START
            };
            self.trace_gc(start_tag, min_free);
        }
        // Port of erts/emulator/beam/erl_gc.c:823-825 (garbage_collect), OTP-29.1.1: the words
        // allocated so far stay counted by call_memory after the collection resets the heap.
        if crate::proc_create::raw::erts_psd_get::<crate::trace_bp::ProcessBreakpointTrace>(
            self.process().psd(),
            crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
        )
        .is_some()
        {
            let allocated = self.process().allocated_words(0);
            crate::trace_bp::adjust_memory_break(self.psd_mut(), allocated);
        }
        if self.process().max_heap_limited() {
            if hibernate {
                self.heap_mut().request_full_sweep();
            }
            let limit = self.process().max_heap();
            let off_heap_words = if limit.include_shared_binaries {
                self.heap().max_heap_off_heap_words()
            } else {
                0
            };
            let checks = self.heap().max_heap_collection_checks(min_free, ygen_usage);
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
                self.erts_set_self_exiting(Term::atom(arinsal_term::atoms::KILLED));
                crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), false);
                return arinsal_term::GcStats {
                    reductions: self.delay_garbage_collection(min_free, fcalls),
                    ..arinsal_term::GcStats::default()
                };
            }
        }
        // `objv`: the caller's roots. erl_gc.c setup_rootset adds the stack and the process
        // fields itself (arinsal_term gc.rs setup_rootset).
        let mut roots = arinsal_term::GcRootSet::new();
        roots.push_range(objv);
        let mut extra_rootset = arinsal_term::GcRootSet::new();
        extra_rootset.push(extra);
        let heap = self.heap_mut();
        let stats = if hibernate {
            heap.collect_hibernate_root_slots(&mut roots, &mut extra_rootset, ygen_usage)
        } else {
            heap.collect_with_root_slots(
                &mut roots,
                &mut extra_rootset,
                min_free,
                (live_hf_end, ygen_usage),
            )
        };
        drop((roots, extra_rootset));
        if traced.is_some() {
            self.trace_gc(end_tag, stats.words_reclaimed as usize);
        }
        crate::natives::erts_debug::after_collection(self.process(), stats.nanoseconds);
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), false);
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
        if crate::current_scheduler_type().is_dirty() {
            return None;
        }
        let size = Process::young_gen_usage(self.heap_mut());
        let major = self.heap().collection_is_major();
        if self.check_for_possibly_long_gc(size, major) {
            return Some(self.delay_garbage_collection(need, fcalls));
        }
        if !major
            && self.heap().minor_falls_back_to_major()
            && self.check_for_possibly_long_gc(size, true)
        {
            let process = self.process();
            let traced = process
                .self_pid()
                .filter(|&pid| crate::trace::flags(process, pid) & crate::trace::GC != 0);
            if traced.is_some() {
                self.trace_gc(arinsal_term::atoms::GC_MINOR_START, need);
                self.trace_gc(arinsal_term::atoms::GC_MINOR_END, 0);
            }
            return Some(self.delay_garbage_collection(need, fcalls));
        }
        None
    }
}

impl Process {
    // Port of erts/emulator/beam/erl_gc.c:606 (young_gen_usage), OTP-29.1.1.
    pub(crate) fn young_gen_usage(heap: &mut ProcessHeap) -> usize {
        let msg_words =
            if heap.abi.sig_qs.flags & arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ != 0 {
                MessageQueue::new(&mut heap.abi.sig_qs).gc_attached_words()
            } else {
                0
            };
        heap.young_gen_usage() + msg_words
    }
}

impl CP<'_> {
    // Port of erts/emulator/beam/erl_gc.c:688 (check_for_possibly_long_gc), OTP-29.1.1.
    pub(crate) fn check_for_possibly_long_gc(&mut self, young_words: usize, major: bool) -> bool {
        let heap = self.heap_mut();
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
        let mut size = young_words + heap.stack_words();
        if major {
            size += heap.old_used_words();
        }
        if size < limit {
            if heap.abi.sig_qs.flags & arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ == 0 {
                return false;
            }
            let sig_cont = crate::SigContRef::<crate::Event>::new(&heap.abi.sig_qs);
            if let Some(len) = sig_cont.private_queue_len(limit - size, ERTS_LONG_GC_MAX_NMSIGS)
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
        heap.set_flag(flag, true);
        // erts_schedule_dirty_sys_execution publishes the work directly in p->state; schedule-out
        // will route the process from that bit to a dirty CPU scheduler.
        self.process().set_dirty_active_sys();
        true
    }

    /// Delay collection, satisfying any allocation and returning its reduction cost.
    // Port of erts/emulator/beam/erl_gc.c:500-602 (delay_garbage_collection),
    // OTP-29.1.1.
    fn delay_garbage_collection(&mut self, need: usize, fcalls: i32) -> u32 {
        if need != 0 {
            self.delay_heap_collection(need);
        } else if !self.heap().has_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            return 1;
        }
        self.heap_mut().set_force_gc(true);
        let reds_left = fcalls.max(0);
        if reds_left > ABANDON_HEAP_COST {
            self.process()
                .add_sched_virtual_reds((reds_left - ABANDON_HEAP_COST) as u32);
        }
        reds_left as u32
    }
}

impl Process {
    /// Run the collection a normal scheduler delayed, on the dirty CPU scheduler.
    // Port of erts/emulator/beam/erl_process.c:11196-11201 (erts_execute_dirty_system_task),
    // OTP-29.1.1: the roots are the `arity` registers the process was scheduled out with.
    pub(crate) fn run_dirty_gc(c_p: *mut Process) {
        use crate::proc_create::raw;

        let flags = raw::process_flags_word(c_p);
        if flags & (F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) == 0 {
            return;
        }
        if flags & F_DIRTY_MAJOR_GC != 0 {
            // F_NEED_FULLSWEEP.
            raw::set_process_flag(c_p, arinsal_term::pflags::F_NEED_FULLSWEEP, true);
        }
        let live = raw::process_arity(c_p);
        raw::verify_dirty_gc_roots(c_p, live, "before dirty GC");
        raw::collect_arg_reg(c_p, live);
        raw::verify_dirty_gc_roots(c_p, live, "after dirty GC");
    }

    // Port of erts/emulator/beam/beam_bif_load.c:1149 (check_process_code), OTP-29.1.1.
    // A process is checked by its code address (`rp->i`) and the native continuation pointers
    // on its stack.
    pub(crate) fn check_code_roots(
        heap: &mut ProcessHeap,
        in_native: impl Fn(usize) -> bool,
    ) -> bool {
        // Port of beam_bif_load.c:1164 (`ErtsInArea(rp->i, mod_start, mod_size)`), OTP-29.1.1.
        if !heap.abi.i.is_null() && in_native(heap.abi.i.addr()) {
            return true;
        }
        for index in 0..heap.stack_words() {
            let Some(term) = heap.stack_get(index) else {
                continue;
            };
            let word = term.tagged_word() as usize;
            if in_native(word) {
                return true;
            }
            // A return or exception trace frame names its traced function by `make_cp(&mfa)`
            // (beam_bp.c:1253); `function_pc` is the entry that follows that MFA.
            if let Some((crate::trace::TraceFrame::Return { function_pc, .. }, _)) =
                crate::trace::trace_frame_at(heap, index)
                && in_native(function_pc)
            {
                return true;
            }
        }
        // Port of erts/emulator/beam/beam_bif_load.c:1186-1214 (check_process_code), OTP-29.1.1.
        // Reached only when `i`, the native function and the stack do not use this module.
        // A saved exception dump that names the module is discarded; the process is still
        // not using the code, so the check returns false and a later purge may free it.
        Self::discard_ftrace_in_code(heap, &in_native);
        false
    }

    /// Drop `freason`, `fvalue` and `ftrace` when the saved stacktrace names `module`.
    // Port of erts/emulator/beam/beam_bif_load.c:1191-1213 (check_process_code), OTP-29.1.1.
    fn discard_ftrace_in_code(heap: &mut ProcessHeap, in_native: &impl Fn(usize) -> bool) {
        let word = heap.abi.ftrace;
        // erts compares with `NIL`. This ABI stores "no trace" as 0 (every other clear of
        // the slot); `NIL` is `0x3b` and would pass the `!= 0` tests that stand in for `!= NIL`.
        if word == 0 || word == Term::NIL.tagged_word() {
            return;
        }
        let term = crate::native_hooks::from_raw(word);
        if !crate::stacktrace::saved_trace_names_code(term, in_native) {
            return;
        }
        heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        heap.abi.exc.fvalue = 0;
        heap.abi.ftrace = 0;
    }
}
