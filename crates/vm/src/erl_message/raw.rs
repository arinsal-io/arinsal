//! Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_message.c (change_off_heap_msgq), OTP-29.1.1.

use super::{MessageHeapBuilder, MessageHp, MessageNode, erts_try_alloc_message_on_heap_fields};
use crate::Process;
use crate::{ErtsThrPrgrLaterOp, Pid, ProcRef, Signal, psflg};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_term::{LiteralAreas, ProcessHeap, Term};
use std::os::fd::RawFd;
use std::ptr::NonNull;

/// The receiver's young heap that `erts_alloc_message_heap_state` reserved a message on, with
/// the MAIN lock the call took (`*plp |= ERTS_PROC_LOCK_MAIN`). The caller copies the message
/// and queues it under that lock; dropping this releases it (`erts_proc_unlock` in the caller
/// of `erts_send_message`).
pub(crate) struct OnHeap<'p> {
    c_p: *mut Process,
    hp: *mut u64,
    _main: Option<crate::MainLock<'p>>,
}

impl OnHeap<'_> {
    #[inline(always)]
    fn heap(&mut self) -> &mut ProcessHeap {
        // SAFETY: MAIN is held, by this value or by the sender when it is the receiver, for as
        // long as `self` is mutably borrowed.
        unsafe { &mut (*self.c_p).heap }
    }

    /// Copy the message and sequential-trace token at the cursor returned by heap allocation.
    // Port of erts/emulator/beam/erl_message.c:815-821,857-863 (erts_send_message), OTP-29.1.1.
    // The copies are code of erts_send_message itself, so this has no frame of its own.
    #[inline(always)]
    pub(crate) fn copy_message(
        &mut self,
        value: Term,
        words: usize,
        token: Term,
        token_words: usize,
        literals: &LiteralAreas,
    ) -> (Term, Term) {
        let mut hp = self.hp;
        let heap = self.heap();
        // SAFETY: the caller measured both live terms, and allocation reserved their total
        // size on the receiver's young heap under MAIN.
        unsafe {
            let value =
                arinsal_term::raw::copy_struct_litopt_at(value, words, &mut hp, heap, literals);
            let token = arinsal_term::raw::copy_struct_at(token, token_words, &mut hp, heap);
            (value, token)
        }
    }

    /// Build in the reserved block and release unused words.
    pub(crate) fn build<R>(
        &mut self,
        words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> R,
    ) -> R {
        let hp = self.hp;
        // SAFETY: allocation advanced the young heap top by words, and MAIN is still held.
        unsafe { MessageHeapBuilder::with_process_heap_at(self.heap(), hp, words, build) }
    }

    /// Initialize the message factory from the reserved block and undo it on failure.
    // Port of erts/emulator/beam/erl_message.c:1248-1277 (erts_factory_message_create), OTP-29.1.1.
    pub(crate) fn build_factory<R>(
        &mut self,
        words: usize,
        build: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Option<R>,
    ) -> Option<R> {
        let hp = self.hp;
        // SAFETY: allocation advanced the young heap top by words, and MAIN is still held.
        unsafe { MessageHeapBuilder::with_process_factory(self.heap(), hp, words, build) }
    }
}

/// `erts_try_alloc_message_on_heap(pp, psp, plp, sz, &hp, &ohp, &on_heap)`: with MAIN held
/// (`*plp & ERTS_PROC_LOCK_MAIN`) or taken by trylock (`*plp |= ERTS_PROC_LOCK_MAIN`), reserve
/// `sz` words on the receiver's young heap; otherwise, or when the heap is volatile, has GC
/// disabled or lacks room, `in_message_fragment`. A MAIN this call took and could not use is
/// released again (`*plp &= ~ERTS_PROC_LOCK_MAIN`).
// Port of erts/emulator/beam/erl_message.c:622 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(super) fn erts_try_alloc_message_on_heap<'p>(
    pp: &'p ProcRef,
    psp: &mut arinsal_term::PsFlg,
    plp: &mut crate::ErtsProcLocks,
    sz: usize,
) -> (MessageNode, MessageHp<'p>) {
    debug_assert!(!psp.intersects(psflg::OFF_HEAP_MSGQ));
    if !psp.intersects(psflg::VOLATILE_HEAP) {
        let main = if *plp & crate::ERTS_PROC_LOCK_MAIN != 0 {
            None
        } else if let Some(main) = pp.try_lock_main() {
            *psp = pp.proc_state().read_nob();
            *plp |= crate::ERTS_PROC_LOCK_MAIN;
            Some(main)
        } else {
            return super::in_message_fragment(sz, false);
        };
        let mut on_heap = OnHeap {
            c_p: pp.ptr().task_ptr(),
            hp: std::ptr::null_mut(),
            _main: main,
        };
        let heap = on_heap.heap();
        if erts_try_alloc_message_on_heap_fields(heap, *psp, sz) {
            let hp = arinsal_term::raw::heap_only_alloc(&mut heap.abi.htop, sz);
            crate::trace_bp::adjust_memory_break(&mut heap.abi.psd, -(sz as i64));
            on_heap.hp = hp;
            return (crate::erts_alloc_message(0), MessageHp::OnHeap(on_heap));
        }
        if on_heap._main.is_some() {
            *plp &= !crate::ERTS_PROC_LOCK_MAIN;
        }
    }
    // in_message_fragment: the state may have turned off-heap under a MAIN taken here.
    super::in_message_fragment(sz, psp.intersects(psflg::OFF_HEAP_MSGQ))
}

impl super::Message {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (is_alive_response), OTP-29.1.1.
    pub(crate) fn is_alive_reply(node: &mut MessageNode, alive: bool) -> Pid {
        // SAFETY: the is-alive signal's constructor initialized the owned node and its tail.
        let requester = unsafe { node.is_alive_response(alive) };
        Pid::from_internal(requester)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sync_suspend_reply), OTP-29.1.1.
    pub(crate) fn prepare_sync_suspend_reply(mut node: MessageNode) -> (MessageNode, Pid, bool) {
        debug_assert!(matches!(node.payload, Signal::SyncSuspend));
        // SAFETY: send_sync_suspend created this signal with an inline reply tuple and request
        // metadata, and the handler owns its node.
        let (message, requester, asynchronous) = unsafe { node.sync_suspend_request() };
        node.clear_next();
        let reply = crate::process::prepared_into_message(node, message);
        (reply, Pid::from_internal(requester), asynchronous)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sync_suspend_reply), OTP-29.1.1.
    pub(crate) fn patch_sync_suspend_reply(node: &mut MessageNode, result: Term) {
        // SAFETY: both callers own the node returned by prepare_sync_suspend_reply.
        unsafe { node.patch_sync_suspend_reply(result) };
    }
}

// Port of erts/emulator/beam/erl_message.c (ErtsChangeOffHeapMessageQueue), OTP-29.1.1.
#[repr(C)]
struct ErtsChangeOffHeapMessageQueue {
    pid: Term,
    lop: ErtsThrPrgrLaterOp,
}

pub(crate) fn schedule_msgq_off_heap(pid: Pid) {
    let data = erts_alloc_fnf(
        ErtsAlcType::MSGQ_CHNG,
        size_of::<ErtsChangeOffHeapMessageQueue>(),
    )
    .expect("allocate ErtsChangeOffHeapMessageQueue")
    .cast::<ErtsChangeOffHeapMessageQueue>();
    // SAFETY: the allocation is sized and aligned for the later operation, whose callback
    // owns it until it sends the signal.
    let lop = unsafe {
        data.as_ptr().write(ErtsChangeOffHeapMessageQueue {
            pid: pid.into(),
            lop: ErtsThrPrgrLaterOp::new(),
        });
        &raw mut (*data.as_ptr()).lop
    };
    crate::erts_schedule_thr_prgr_later_op(change_off_heap_msgq, data.as_ptr().cast(), lop);
}

// Port of erts/emulator/beam/erl_message.c (change_off_heap_msgq) and
// erl_proc_sig_queue.c (erts_proc_sig_send_move_msgq_off_heap), OTP-29.1.1.
fn change_off_heap_msgq(data: *mut ()) {
    let data = NonNull::new(data.cast::<ErtsChangeOffHeapMessageQueue>()).expect("later op data");
    // SAFETY: only the scheduled operation uses this allocation, which its caller initialized.
    let pid = Pid::from_term(unsafe { data.as_ref().pid }).expect("internal pid");
    crate::erl_proc_sig_queue::handle::adj_msgq::erts_proc_sig_send_move_msgq_off_heap(pid);
    erts_free(ErtsAlcType::MSGQ_CHNG, data.cast());
}

/// The term and descriptor from a prepared NIF select signal.
pub(crate) fn nif_select_signal_data(node: &MessageNode) -> (Term, RawFd) {
    debug_assert!(matches!(node.payload, Signal::NifSelect));
    // SAFETY: Message::nif_select_node writes the fragment tail before publishing
    // the signal. The queue keeps the node and its fragment intact.
    unsafe { node.nif_select_data() }
}

/// Read the fragment tail of a prepared GEN_EXIT.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (get_exit_signal_data), OTP-29.1.1.
pub(crate) fn exit_signal_data(
    fragment: &arinsal_term::message::FragmentMut<'_>,
) -> arinsal_term::message::ExitSignalData {
    // SAFETY: GEN_EXIT is published only after constructing ErtsExitSignalData in the tail.
    unsafe { fragment.exit_signal_data() }
}
