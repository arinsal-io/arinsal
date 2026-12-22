//! Port of erts/emulator/beam/erl_proc_sig_queue.c (receive marker block), OTP-29.1.1.

use super::{ErtsRecvMarkerBlock, Marker};
use crate::OwnedSignal;
use crate::Process;
use crate::process::{MessageNode, MessageNodePtr};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_term::message::ErtsMessageRef;
use std::ptr::{NonNull, null_mut};

/// `ERTS_SIG_IS_RECV_MARKER(c_p->sig_qs.first)` with MAIN held.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2343, OTP-29.1.1.
#[inline(always)]
pub(super) fn first_is_receive_marker(process: &Process) -> bool {
    process
        .heap
        .abi
        .sig_qs
        .first
        .is_some_and(|first| Marker::is_marker_node(first.cast()))
}

impl Process {}

pub(super) fn recv_marker_block(slot: &*mut ErtsRecvMarkerBlock) -> Option<&ErtsRecvMarkerBlock> {
    // SAFETY: the queue slot owns the initialized block whenever it is non-null.
    unsafe { slot.as_ref() }
}

pub(super) fn recv_marker_block_mut(
    slot: &mut *mut ErtsRecvMarkerBlock,
) -> Option<&mut ErtsRecvMarkerBlock> {
    // SAFETY: the process owns the block under MAIN, and the slot is borrowed exclusively.
    unsafe { slot.as_mut() }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (recv_marker_alloc_block), OTP-29.1.1.
pub(super) fn recv_marker_alloc_block(slot: &mut *mut ErtsRecvMarkerBlock) {
    debug_assert!(slot.is_null());
    let ptr = erts_alloc_fnf(ErtsAlcType::RECV_MARK_BLK, size_of::<ErtsRecvMarkerBlock>())
        .expect("allocate ErtsRecvMarkerBlock")
        .cast::<ErtsRecvMarkerBlock>();
    // SAFETY: the typed allocation is sized and aligned for the block.
    unsafe { ptr.as_ptr().write(ErtsRecvMarkerBlock::new_block()) };
    *slot = ptr.as_ptr();
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (recv_marker_deallocate,
// erts_proc_sig_cleanup_queues), OTP-29.1.1.
pub(crate) fn recv_marker_free_block(slot: &mut *mut ErtsRecvMarkerBlock) {
    if let Some(block) = NonNull::new(std::mem::replace(slot, null_mut())) {
        erts_free(ErtsAlcType::RECV_MARK_BLK, block.cast());
    }
}

impl crate::CP<'_> {
    /// Remove the matched message under MAIN and leave the receive.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1091-1171 (beam_jit_remove_message)
    // and erl_proc_sig_queue.h:2366-2382 (erts_msgq_unlink_msg_set_save_first), OTP-29.1.1.
    #[inline]
    pub(crate) fn remove_message(&mut self) {
        let save = self.heap().abi.sig_qs.save;
        // MAIN covers the private queue. The instruction matched the message at save.
        let node = ErtsMessageRef::load_next(save).expect("the matched message is at save");
        let typed: MessageNodePtr = node.cast();
        let message = MessageNode::message_words_of(typed);
        crate::seq_trace::remove_message_token(self, message.token, message.term);

        // save is still the next field naming node. MAIN keeps these links exclusive.
        let next = ErtsMessageRef::load_next(ErtsMessageRef::next_field(node));
        ErtsMessageRef::store_next(save, next);
        let qs = &mut self.heap_mut().abi.sig_qs;
        qs.mq_len -= 1;
        *qs.unfetched.get_mut() = 0;
        crate::natives::erts_debug::erts_chk_sys_mon_long_msgq_off(self);
        if let Some(next) = next {
            Marker::set_prev_next_at(next, save);
        } else {
            self.heap_mut().abi.sig_qs.last = self.heap().abi.sig_qs.save;
        }
        self.msgq_set_save_first();
        self.cancel_receive_timer();
        // SAFETY: the queue owned node and it is now fully unlinked.
        let node = unsafe { OwnedSignal::from_raw(typed) };
        self.erts_save_message_in_proc(node);
        self.set_delay_gc(false);
    }
}
