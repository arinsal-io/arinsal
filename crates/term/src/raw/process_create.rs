//! The two stages of a new process struct: `early_init_process_struct`, which
//! `erts_ptab_new_element` runs before it publishes the element, and the fields
//! `erl_create_process` sets afterwards.
// Port of erts/emulator/beam/erl_process.c (early_init_process_struct, alloc_process,
// erl_create_process), OTP-29.1.1.

use crate::Term;
use crate::heap::{ErtsFrameLayout, NativeAbi, erts_frame_layout};
use crate::ptab::ErtsPTabElementCommon;
use arinsal_alloc::typed::ErtsAlcType;
use std::sync::atomic::AtomicPtr;

/// `CP_SIZE`: the words `erl_create_process` reserves at the top of the new stack.
// Port of erts/emulator/beam/erl_process.c:12599 (`p->stop = p->hend - CP_SIZE`), OTP-29.1.1.
#[inline(always)]
pub fn cp_size() -> usize {
    match erts_frame_layout() {
        ErtsFrameLayout::Ra => 1,
        ErtsFrameLayout::FpRa => 2,
    }
}

/// The part of `erl_create_process` the heap size settled: what `spawned_fields` takes.
pub struct SpawnedHeap {
    /// `sz`: the initial heap in words.
    pub words: usize,
    /// `p->min_heap_size`.
    pub min_heap_size: usize,
    /// `p->min_vheap_size`.
    pub min_vheap_size: u64,
    /// `p->fcalls`.
    pub fcalls: i32,
    /// `p->arity`.
    pub arity: u8,
}

/// `early_init_process_struct`: the id, `xstate`, `dirty_sys_tasks`, the run queue,
/// `sig_inq_buffers`, `state` and the process locks, all locked. It runs inside
/// `erts_ptab_new_element`, with the identifier data and before the process is published.
///
/// # Safety
/// `abi` is the start of a process block of `ERTS_ALC_T_PROC` size that no other thread
/// reads until the table publishes it, and `init_started_interval` ran on its `common`.
// Port of erts/emulator/beam/erl_process.c:12159 (early_init_process_struct), OTP-29.1.1.
pub unsafe fn early_init_process_struct(
    abi: *mut NativeAbi,
    id: u64,
    state: crate::PsFlg,
    run_queue: *mut crate::ErtsRunQueueHead,
) {
    // SAFETY: the caller owns the unpublished block; every field is written once, in place.
    unsafe {
        ErtsPTabElementCommon::init_id(&raw mut (*abi).common, id);
        (&raw mut (*abi).xstate).write(crate::ErtsPxsState::new(crate::PxsFlg::EMPTY));
        (&raw mut (*abi).dirty_sys_tasks).write(std::cell::UnsafeCell::new(
            crate::erl_process_sys_task::DirtySysTasks::EMPTY,
        ));
        (&raw mut (*abi).run_queue).write(AtomicPtr::new(run_queue));
        (&raw mut (*abi).sig_inq_buffers).write(crate::erl_proc_sig_queue::BufferArraySlot::new());
        (&raw mut (*abi).state).write(crate::ErtsPsState::new(state));
        // `erts_proc_lock_init(proc)`: every lock is held by the creator.
        (&raw mut (*abi).lock).write(crate::erl_process_lock::ErtsProcLock::new());
    }
}

/// Every `struct process` field `early_init_process_struct` leaves, for a process that has
/// not run: the young heap of `heap.words` words with the stack reserved at its top
/// (`p->stop = p->hend - CP_SIZE`), the spawn heap options and the defaults of
/// `erts_init_empty_process`. The stack holds the return address of the first function
/// (`beam_normal_exit`, `exit_cp`), and under `FP_RA` a null frame pointer under it.
///
/// # Safety
/// `abi` is the start of a process block on which `early_init_process_struct` ran and
/// whose process locks the caller holds. Nothing else writes the fields.
// Port of erts/emulator/beam/erl_process.c (erl_create_process: the fields set after
// alloc_process, with `p->rcount = 0` and `p->heap = NULL` of alloc_process), OTP-29.1.1.
#[inline(always)]
pub unsafe fn erl_create_process_fields(abi: *mut NativeAbi, heap: SpawnedHeap, exit_cp: Term) {
    let SpawnedHeap {
        words,
        min_heap_size,
        min_vheap_size,
        fcalls,
        arity,
    } = heap;
    // The heap block is allocated before the fields are written: with no call between the
    // value and the stores, they go straight into the process block.
    let base = crate::raw::heap_words::heap_alloc(ErtsAlcType::HEAP, words);
    let hend = base.wrapping_add(words);
    let late = NativeAbi {
        htop: base,
        stop: hend.wrapping_sub(cp_size()),
        heap: base,
        hend,
        heap_sz: words,
        high_water: base,
        fcalls,
        arity,
        // erl_process.c:12562 (erl_create_process), OTP-29.1.1.
        min_heap_size,
        min_vheap_size,
        // erl_process.c:12606 (`p->bin_vheap_sz = p->min_vheap_size`).
        bin_vheap_sz: min_vheap_size,
        // erl_process.c:12563/12569 (`p->min_vheap_size`, the spawn option or
        // BIN_VH_MIN_SIZE, normalized when parsed) and :12607 (`p->bin_old_vheap_sz`).
        bin_old_vheap_sz: min_vheap_size,
        ..NativeAbi::default()
    };
    // Exhaustive: a new field of the process struct must be placed in one of the two stages.
    let NativeAbi {
        common: _,
        htop,
        stop,
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        frame_pointer,
        exc,
        fcalls,
        flags,
        rcount,
        schedule_count,
        arity,
        max_arg_reg,
        _pad_135,
        arg_reg,
        def_arg_reg,
        heap,
        hend,
        abandoned_heap,
        heap_sz,
        min_heap_size,
        min_vheap_size,
        max_heap_size,
        i,
        catches,
        return_trace_frames,
        reds,
        group_leader,
        ftrace,
        next,
        uniq,
        sig_qs,
        bif_timers,
        dictionary,
        seq_trace_clock,
        seq_trace_lastcnt,
        seq_trace_token,
        u,
        current,
        parent,
        static_flags,
        gen_gcs,
        max_gen_gcs,
        high_water,
        old_hend,
        old_htop,
        old_heap,
        off_heap,
        wrt_bins,
        mbuf,
        live_hf_end,
        msg_frag,
        mbuf_sz,
        psd,
        bin_vheap_sz,
        bin_old_vheap_sz,
        bin_old_vheap,
        sys_task_qs,
        dirty_sys_tasks: _,
        state: _,
        xstate: _,
        sig_inq_contention_counter,
        sig_inq,
        sig_inq_buffers: _,
        trace_msg_q,
        lock: _,
        scheduler_data,
        run_queue: _,
        paused_bif_timers,
        _shared,
    } = late;
    // SAFETY: the caller owns the block; each late field is written once and the early
    // fields are left as `early_init_process_struct` wrote them.
    unsafe {
        ErtsPTabElementCommon::init_late(&raw mut (*abi).common);
        macro_rules! write_fields {
            ($($field:ident),* $(,)?) => {
                $((&raw mut (*abi).$field).write($field);)*
            };
        }
        write_fields!(
            htop,
            stop,
            exc,
            fcalls,
            flags,
            rcount,
            schedule_count,
            arity,
            max_arg_reg,
            _pad_135,
            arg_reg,
            def_arg_reg,
            heap,
            hend,
            abandoned_heap,
            heap_sz,
            min_heap_size,
            min_vheap_size,
            max_heap_size,
            i,
            catches,
            return_trace_frames,
            reds,
            group_leader,
            ftrace,
            next,
            uniq,
            sig_qs,
            bif_timers,
            dictionary,
            seq_trace_clock,
            seq_trace_lastcnt,
            seq_trace_token,
            u,
            current,
            parent,
            static_flags,
            gen_gcs,
            max_gen_gcs,
            high_water,
            old_hend,
            old_htop,
            old_heap,
            off_heap,
            wrt_bins,
            mbuf,
            live_hf_end,
            msg_frag,
            mbuf_sz,
            psd,
            bin_vheap_sz,
            bin_old_vheap_sz,
            bin_old_vheap,
            sys_task_qs,
            sig_inq_contention_counter,
            sig_inq,
            trace_msg_q,
            scheduler_data,
            paused_bif_timers,
            _shared,
        );
        // erl_process.c:12618-12628: the first function returns to `beam_normal_exit`.
        match erts_frame_layout() {
            ErtsFrameLayout::Ra => stop.write(exit_cp.0),
            ErtsFrameLayout::FpRa => {
                stop.write(crate::make_cp(crate::ErtsCodePtr::NULL).0);
                stop.add(1).write(exit_cp.0);
            }
        }
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        (&raw mut (*abi).frame_pointer).write(match erts_frame_layout() {
            ErtsFrameLayout::Ra => frame_pointer,
            ErtsFrameLayout::FpRa => stop,
        });
    }
}
