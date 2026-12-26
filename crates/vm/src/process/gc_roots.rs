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
    /// `garbage_collect_hibernate` after its dirty check: every live term moves into a new
    /// young heap of the exact size, with no old heap. erts neither traces this collection
    /// nor checks the max heap size or the system monitor here.
    // Port of erts/emulator/beam/erl_gc.c:1003-1127 (garbage_collect_hibernate), OTP-29.1.1.
    pub(crate) fn garbage_collect_hibernate(
        &mut self,
        mut objv: arinsal_term::GcRootRange<'_>,
    ) -> arinsal_term::GcStats {
        // erl_gc.c:1022-1023: a dirty hibernation subsumes the pending collections.
        if crate::current_scheduler_type().is_dirty() {
            self.heap_mut().set_flag(
                F_DIRTY_GC_HIBERNATE | F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC,
                false,
            );
        }
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), true);
        let ygen_usage = self.heap().young_gen_usage();
        let stats = self
            .heap_mut()
            .collect_hibernate_root_slots(std::slice::from_mut(&mut objv), ygen_usage);
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), false);
        stats
    }

    /// `garbage_collect(p, live_hf_end, need, objv, nobj, fcalls, max_young_gen_usage)`:
    /// `objv` is the root array the caller holds (the register array `reg[..live]`, or
    /// `c_p->arg_reg` of a process that is not running), never read back from the process.
    /// `incoming` is not a part of `need`.
    // Port of erts/emulator/beam/erl_gc.c:758-964 (garbage_collect), OTP-29.1.1.
    pub(crate) fn garbage_collect(
        &mut self,
        live_hf_end: usize,
        mut objv: arinsal_term::GcRootRange<'_>,
        need: usize,
        fcalls: i32,
        max_young_gen_usage: usize,
        incoming: arinsal_term::Incoming,
    ) -> arinsal_term::GcStats {
        let delayed = |reductions| arinsal_term::GcStats {
            reductions,
            ..arinsal_term::GcStats::default()
        };
        // erl_gc.c:780-785: delay when disabled, delayed or exiting.
        if self.heap().has_flag(F_DISABLE_GC | F_DELAY_GC)
            || self.process().erts_c_p_state_exiting()
        {
            return delayed(self.delay_garbage_collection(need, fcalls));
        }
        // erl_gc.c:787. Sizing an attached external message can log corrupt data and kill the
        // connection.
        let mut ext_msg_usage = 0;
        let ygen_usage = if max_young_gen_usage == 0 {
            Process::young_gen_usage(self.heap_mut(), &mut ext_msg_usage)
        } else {
            max_young_gen_usage
        } + incoming.words;
        // erl_gc.c:789-793: a potentially long collection goes to a dirty CPU scheduler.
        let dirty = crate::current_scheduler_type().is_dirty();
        if !dirty {
            self.check_for_possibly_long_gc(ygen_usage);
            if self.heap().has_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
                return delayed(self.delay_garbage_collection(need, fcalls));
            }
        }
        // erl_gc.c:800-806.
        let _msacc = crate::erts_msacc_push_and_set_state(crate::MsaccState::Gc);
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), true);
        // erl_gc.c:823-826: the words allocated so far stay counted by call_memory after the
        // collection resets the heap.
        if crate::proc_create::raw::erts_psd_get::<crate::trace_bp::ProcessBreakpointTrace>(
            self.process().psd(),
            crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
        )
        .is_some()
        {
            let allocated = self.process().allocated_words(0);
            crate::trace_bp::adjust_memory_break(self.psd_mut(), allocated);
        }
        let traced = crate::trace::flags(self.process()) & crate::trace::GC != 0;
        let roots = std::slice::from_mut(&mut objv);
        let gc_args = arinsal_term::GcArgs {
            live_hf_end,
            ygen_usage,
            incoming_binaries: incoming.binaries,
        };
        let mut collected = None;
        // erl_gc.c:831-856: a minor collection unless a full sweep is due; one that finds no
        // room in the old heap (`-1`) continues as a major collection.
        if !self.heap().collection_is_major() {
            if traced {
                self.trace_gc(arinsal_term::atoms::GC_MINOR_START, need);
            }
            // erl_gc.c:1435-1458 (minor_collection): the max heap size check comes first.
            if self.max_heap_size_reached(|heap| {
                heap.minor_max_heap_check(need + incoming.words + ext_msg_usage, ygen_usage)
            }) {
                return self.max_heap_size_kill(need, fcalls);
            }
            match self.heap_mut().minor_collection(
                roots,
                need + incoming.words + ext_msg_usage,
                gc_args,
            ) {
                Some(stats) => {
                    if dirty {
                        self.heap_mut().set_flag(F_DIRTY_MINOR_GC, false);
                    }
                    collected = Some((stats, arinsal_term::atoms::GC_MINOR_END));
                }
                None => {
                    if traced {
                        self.trace_gc(arinsal_term::atoms::GC_MINOR_END, 0);
                    }
                    if !dirty {
                        self.heap_mut().request_full_sweep();
                        self.check_for_possibly_long_gc(ygen_usage);
                        if self.heap().has_flag(F_DIRTY_MAJOR_GC) {
                            // erl_gc.c:877-886 (delay_gc_after_start).
                            crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), false);
                            return delayed(self.delay_garbage_collection(need, fcalls));
                        }
                    }
                }
            }
        }
        let (mut stats, end_tag) = match collected {
            Some(collected) => collected,
            None => {
                // erl_gc.c:857-870 (do_major_collection).
                if traced {
                    self.trace_gc(arinsal_term::atoms::GC_MAJOR_START, need);
                }
                // erl_gc.c:1891-1904 (major_collection): the max heap size check.
                if self.max_heap_size_reached(|heap| heap.major_max_heap_check(ygen_usage)) {
                    return self.max_heap_size_kill(need, fcalls);
                }
                let stats = self.heap_mut().major_collection(
                    roots,
                    need + incoming.words + ext_msg_usage,
                    gc_args,
                );
                if dirty {
                    self.heap_mut()
                        .set_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC, false);
                }
                (stats, arinsal_term::atoms::GC_MAJOR_END)
            }
        };
        // The incoming words were counted as used before the collection and are not on the heap yet.
        // The process pays for them as in OTP, where the collection moves them.
        if incoming.words != 0 {
            stats.words_reclaimed -= incoming.words as u64;
            stats.reductions = stats.cost(incoming.words);
        }
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), false);
        if traced {
            self.trace_gc(end_tag, stats.words_reclaimed as usize);
        }
        crate::natives::erts_debug::after_collection(self.process(), stats.nanoseconds);
        crate::erts_proc_sched_data_ref(self.process(), |esdp| {
            esdp.record_garbage_collection(stats.words_reclaimed);
        });
        self.heap_mut()
            .set_flag(arinsal_term::pflags::F_HIBERNATED, false);
        // erl_gc.c:961: `ASSERT(need <= HEAP_LIMIT(p) - HEAP_TOP(p))`.
        debug_assert!(
            self.heap().heap_words_left() >= need,
            "garbage_collect left less than need below HEAP_LIMIT"
        );
        stats
    }

    /// `has_reached_max_heap_size` and `reached_max_heap_size` for the heap size the
    /// collection would leave, as `check` computes it from the heap.
    // Port of erts/emulator/beam/erl_gc.c:3726-3738 (has_reached_max_heap_size), OTP-29.1.1.
    fn max_heap_size_reached(
        &mut self,
        check: impl FnOnce(&ProcessHeap) -> arinsal_term::MaxHeapCollectionCheck,
    ) -> bool {
        if !self.process().max_heap_limited() {
            return false;
        }
        let limit = self.process().max_heap();
        let off_heap_words = if limit.include_shared_binaries {
            self.heap().max_heap_off_heap_words()
        } else {
            0
        };
        let check = check(self.heap());
        (check.total_heap_size as u64).saturating_add(off_heap_words) > limit.size
            && reached_max_heap_size(self, limit, check)
    }

    /// A process configured to be killed at its max heap size is made exiting and its
    /// collection delayed; it leaves through `do_schedule` and terminates at `beam_exit`.
    /// There is no gc end trace and no system monitor message.
    // Port of erts/emulator/beam/erl_gc.c:870-886 (garbage_collect: `reds == -2`), OTP-29.1.1.
    fn max_heap_size_kill(&mut self, need: usize, fcalls: i32) -> arinsal_term::GcStats {
        self.erts_set_self_exiting(Term::atom(arinsal_term::atoms::KILLED));
        crate::proc_create::raw::set_proc_state_gc(self.as_ptr(), false);
        arinsal_term::GcStats {
            reductions: self.delay_garbage_collection(need, fcalls),
            ..arinsal_term::GcStats::default()
        }
    }
}

impl Process {
    // Port of erts/emulator/beam/erl_gc.c:606 (young_gen_usage), OTP-29.1.1.
    pub(crate) fn young_gen_usage(heap: &mut ProcessHeap, ext_msg_usage: &mut usize) -> usize {
        let msg_words =
            if heap.abi.sig_qs.flags & arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ != 0 {
                MessageQueue::new(&mut heap.abi.sig_qs).gc_attached_words(ext_msg_usage)
            } else {
                0
            };
        heap.young_gen_usage() + msg_words
    }
}

impl CP<'_> {
    // Port of erts/emulator/beam/erl_gc.c:688 (check_for_possibly_long_gc), OTP-29.1.1.
    pub(crate) fn check_for_possibly_long_gc(&mut self, young_words: usize) -> bool {
        let heap = self.heap_mut();
        let major = heap.collection_is_major();
        // erl_gc.h:26 (ERTS_POTENTIALLY_LONG_GC_HSIZE).
        const DEFAULT_LIMIT: usize = 128 * 1024;
        const ERTS_LONG_GC_MAX_NMSIGS: isize = 1000;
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
            let max_len = limit - size;
            let len = heap
                .abi
                .sig_qs
                .erts_proc_sig_privqs_len(max_len as isize, ERTS_LONG_GC_MAX_NMSIGS);
            if len >= 0 && (len as usize) < max_len {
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
    fn delay_garbage_collection(&mut self, need: usize, fcalls: i32) -> i32 {
        if need != 0 {
            self.delay_heap_collection(need);
        } else if !self.heap().has_flag(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            return 1;
        }
        self.heap_mut().set_force_gc(true);
        // ERTS_REDS_LEFT is FCALLS directly under BeamAsm.
        let reds_left = fcalls;
        if reds_left > ABANDON_HEAP_COST {
            self.process()
                .add_sched_virtual_reds((reds_left - ABANDON_HEAP_COST) as u32);
        }
        reds_left
    }
}

impl Process {
    /// Run the collection a normal scheduler delayed, on the dirty CPU scheduler.
    // Port of erts/emulator/beam/erl_process.c:11196-11201 (erts_execute_dirty_system_task),
    // OTP-29.1.1: the roots are the `arity` registers the process was scheduled out with.
    pub(crate) fn run_dirty_gc(c_p: *mut Process) {
        use crate::proc_create::raw;

        let flags = raw::process_flags_word(c_p);
        if !flags.intersects(F_DIRTY_MAJOR_GC | F_DIRTY_MINOR_GC) {
            return;
        }
        if flags.intersects(F_DIRTY_MAJOR_GC) {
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
        if !heap.abi.i.is_null()
            && in_native(crate::beam_ranges::erts_tier2_code_pc(heap.abi.i.addr()))
        {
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
        let trace = heap.abi.ftrace;
        if trace == Term::NIL || !crate::stacktrace::saved_trace_names_code(trace, in_native) {
            return;
        }
        heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        heap.abi.exc.fvalue = Term::NIL;
        heap.abi.ftrace = Term::NIL;
    }
}
