//! The two stages of a new process struct: `early_init_process_struct`, which
//! `erts_ptab_new_element` runs before it publishes the element, and the fields
//! `erl_create_process` sets afterwards.
// Port of erts/emulator/beam/erl_process.c (early_init_process_struct, alloc_process,
// erl_create_process), OTP-29.1.1.

use crate::ptab::ErtsPTabElementCommon;
use crate::{ErtsFrameLayout, NativeAbi, Term, erts_frame_layout};
use arinsal_alloc::typed::ErtsAlcType;
use std::sync::atomic::AtomicPtr;

macro_rules! write_process_field {
    ($abi:expr, $field:ident, $value:expr) => {{
        // SAFETY: the live process block contains this field at its native offset.
        let slot = unsafe { &raw mut (*$abi).$field };
        // SAFETY: the creator exclusively owns this field at this initialization stage.
        unsafe { slot.write($value) };
    }};
}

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
    // SAFETY: the unpublished process block contains the partially initialized common header.
    let common = unsafe { &raw mut (*abi).common };
    // SAFETY: the creator owns the header, and init_started_interval has run.
    unsafe { ErtsPTabElementCommon::init_id(common, id) };
    write_process_field!(abi, xstate, crate::ErtsPxsState::new(crate::PxsFlg::EMPTY));
    write_process_field!(
        abi,
        dirty_sys_tasks,
        std::cell::UnsafeCell::new(crate::erl_process_sys_task::DirtySysTasks::EMPTY)
    );
    write_process_field!(abi, run_queue, AtomicPtr::new(run_queue));
    write_process_field!(
        abi,
        sig_inq_buffers,
        crate::erl_proc_sig_queue::BufferArraySlot::new()
    );
    write_process_field!(abi, state, crate::ErtsPsState::new(state));
    // `erts_proc_lock_init(proc)`: every lock is held by the creator.
    write_process_field!(abi, lock, crate::erl_process_lock::ErtsProcLock::new());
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
        uniq_map,
        map_callers,
        _shared,
    } = late;
    // SAFETY: the locked process block contains the common header initialized by the creator.
    let common = unsafe { &raw mut (*abi).common };
    // SAFETY: early_init_process_struct initialized the common id, and this caller holds the locks.
    unsafe { ErtsPTabElementCommon::init_late(common) };
    macro_rules! write_fields {
        ($($field:ident),* $(,)?) => {
            $(write_process_field!(abi, $field, $field);)*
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
        uniq_map,
        map_callers,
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
        ErtsFrameLayout::Ra => {
            // SAFETY: the new heap reserves one stack word at stop.
            unsafe { stop.write(exit_cp.0) };
        }
        ErtsFrameLayout::FpRa => {
            // SAFETY: stop is the reserved frame-pointer slot of the new stack.
            unsafe { stop.write(crate::make_cp(crate::ErtsCodePtr::NULL).0) };
            // SAFETY: the return address is the second reserved stack word.
            unsafe { stop.wrapping_add(1).write(exit_cp.0) };
        }
    }
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    write_process_field!(
        abi,
        frame_pointer,
        match erts_frame_layout() {
            ErtsFrameLayout::Ra => frame_pointer,
            ErtsFrameLayout::FpRa => stop,
        }
    );
}
