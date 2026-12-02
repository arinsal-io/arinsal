//! Port of erts/emulator/beam/erl_proc_sig_queue.c (receive marker block), OTP-29.1.1.

use super::{Marker, ReceiveMarkers};
use crate::Process;
use crate::process::{MessageNodePtr, queued_mut};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_sched::OwnedSignal;
use arinsal_term::GcRootSet;
use std::ffi::c_void;
use std::ptr::{NonNull, null_mut};

/// Read the scheduler address published by schedule-in for the native `loop_rec`.
// Port of erts/emulator/beam/erl_process.h:2595 (erts_proc_sched_data), OTP-29.1.1.
pub(super) fn receive_scheduler_data(c_p: *const Process) -> arinsal_sched::SchedDataAddr<Process> {
    // SAFETY: the native fragment passes the running process under MAIN.
    unsafe { (*c_p).scheduler_data.addr() }
}

/// `ERTS_SIG_IS_RECV_MARKER(c_p->sig_qs.first)` with MAIN held.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2343, OTP-29.1.1.
#[inline(always)]
pub(super) fn first_is_receive_marker(process: &Process) -> bool {
    NonNull::new(std::ptr::with_exposed_provenance_mut(
        process.heap.abi.sig_qs.first,
    ))
    .is_some_and(Marker::is_marker_node)
}

impl Process {
    /// Remove the matched message under MAIN and leave the receive.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1091-1171 (beam_jit_remove_message)
    // and erl_proc_sig_queue.h:2366-2382 (erts_msgq_unlink_msg_set_save_first), OTP-29.1.1.
    #[inline]
    pub(crate) fn remove_message(&mut self) {
        let save = std::ptr::with_exposed_provenance_mut::<Option<MessageNodePtr>>(
            self.heap.abi.sig_qs.save,
        );
        // SAFETY: MAIN covers the private queue. The instruction matched the message at save.
        let node = unsafe { *save }.expect("the matched message is at save");
        let message = queued_mut(OwnedSignal::value_mut_of(node).expect("matched message node"));
        let state = message.take_received_token();
        if crate::seq_trace::needs_receive(&state, self) {
            crate::seq_trace::on_receive(self, state, message.term());
        }

        // SAFETY: save is still the next field naming node. MAIN keeps these links exclusive.
        let next = unsafe {
            let next = (*node.as_ptr()).next;
            *save = next;
            next
        };
        self.heap.abi.sig_qs.mq_len -= 1;
        crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_off(self);
        if let Some(next) = next {
            // SAFETY: next has just been linked at save under MAIN.
            unsafe { Marker::set_prev_next_at(next, save) };
        } else {
            self.heap.abi.sig_qs.last = self.heap.abi.sig_qs.save;
        }
        self.msgq_set_save_first();
        self.cancel_receive_timer();
        // SAFETY: the queue owned node and it is now fully unlinked.
        let node = unsafe { OwnedSignal::from_raw(node) };
        self.erts_save_message_in_proc(node);
        self.set_delay_gc(false);
    }
}

pub(super) fn recv_marker_block(slot: &*mut c_void) -> Option<&ReceiveMarkers> {
    // SAFETY: the queue slot owns the initialized block whenever it is non-null.
    unsafe { slot.cast::<ReceiveMarkers>().as_ref() }
}

pub(super) fn recv_marker_block_mut(slot: &mut *mut c_void) -> Option<&mut ReceiveMarkers> {
    // SAFETY: the process owns the block under MAIN, and the slot is borrowed exclusively.
    unsafe { slot.cast::<ReceiveMarkers>().as_mut() }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (recv_marker_alloc_block), OTP-29.1.1.
pub(super) fn recv_marker_alloc_block(slot: &mut *mut c_void) {
    debug_assert!(slot.is_null());
    let ptr = erts_alloc_fnf(ErtsAlcType::RECV_MARK_BLK, size_of::<ReceiveMarkers>())
        .expect("allocate ErtsRecvMarkerBlock")
        .cast::<ReceiveMarkers>();
    // SAFETY: the typed allocation is sized and aligned for the block.
    unsafe { ptr.as_ptr().write(ReceiveMarkers::new_block()) };
    *slot = ptr.as_ptr().cast();
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (recv_marker_deallocate,
// erts_proc_sig_cleanup_queues), OTP-29.1.1.
pub(crate) fn recv_marker_free_block(slot: &mut *mut c_void) {
    if let Some(block) = NonNull::new(std::mem::replace(slot, null_mut())) {
        erts_free(ErtsAlcType::RECV_MARK_BLK, block.cast());
    }
}

// Port of erts/emulator/beam/erl_gc.c (setup_rootset), OTP-29.1.1.
pub(crate) fn put_recv_marker_refs(slot: *mut c_void, roots: &mut GcRootSet<'_>) {
    // SAFETY: the process owns the block throughout collection under MAIN. The collector
    // only borrows these reference words, in the allocation separate from the queue header.
    if let Some(block) = unsafe { slot.cast::<ReceiveMarkers>().as_mut() } {
        roots.push(&mut block.refs);
    }
}
