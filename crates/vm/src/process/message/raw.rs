//! Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_message.c (change_off_heap_msgq), OTP-29.1.1.

use super::{MessageNode, erts_try_alloc_message_on_heap_fields};
use crate::Process;
use crate::proc_create::raw::ErtsPSD;
use crate::{ErtsThrPrgrLaterOp, Pid, ProcRef, Scheduler, Signal, psflg};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_term::{ProcessHeap, Term};
use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::sync::atomic::AtomicPtr;

/// The receiver's young heap that `erts_alloc_message_heap_state` reserved a message on, with
/// the MAIN lock the call took (`*plp |= ERTS_PROC_LOCK_MAIN`). The caller copies the message
/// and queues it under that lock; dropping this releases it (`erts_proc_unlock` in the caller
/// of `erts_send_message`).
pub(in crate::process) struct OnHeap<'p> {
    c_p: *mut Process,
    _main: Option<crate::MainLock<'p>>,
}

impl OnHeap<'_> {
    /// `HEAP_TOP(pp)` and `pp`'s PSD, for the copy and `erts_adjust_memory_break`.
    #[inline(always)]
    pub(in crate::process) fn heap_psd(&mut self) -> (&mut ProcessHeap, &mut AtomicPtr<ErtsPSD>) {
        // SAFETY: MAIN is held, by this value or by the sender when it is the receiver, for as
        // long as `self` is mutably borrowed; the heap and the PSD slot are disjoint fields.
        unsafe {
            (
                &mut (*self.c_p).heap,
                &mut *crate::Process::psd_at(self.c_p),
            )
        }
    }
}

/// `erts_alloc_message_heap_state(pp, psp, plp, sz, ..)` for the on-heap case: with MAIN held
/// (`current`, the sender is the receiver) or taken by trylock, reserve room for `words` on
/// the receiver's heap. `None` selects the message fragment; `*state` then holds the state
/// that selects its layout (read again under MAIN when the trylock succeeded).
// Port of erts/emulator/beam/erl_process.h:2879 (erts_alloc_message_heap_state) and
// erl_message.c:622 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(in crate::process) fn erts_alloc_message_heap_state<'p>(
    receiver: &'p ProcRef,
    current: Option<*mut Process>,
    state: &mut u32,
    words: usize,
) -> Option<OnHeap<'p>> {
    if *state & (psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) != 0 {
        return None;
    }
    let mut on_heap = match current {
        Some(c_p) => OnHeap { c_p, _main: None },
        None => {
            let main = receiver.try_lock_main()?;
            *state = receiver
                .proc_state()
                .load(std::sync::atomic::Ordering::Relaxed);
            OnHeap {
                c_p: receiver.ptr().task_ptr(),
                _main: Some(main),
            }
        }
    };
    // `in_message_fragment` after `erts_proc_unlock(pp, ERTS_PROC_LOCK_MAIN)`: dropping
    // `on_heap` releases a MAIN this call took.
    let (heap, _) = on_heap.heap_psd();
    erts_try_alloc_message_on_heap_fields(heap, *state & !psflg::OFF_HEAP_MSGQ, words)
        .then_some(on_heap)
}

impl super::Message {
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (is_alive_response), OTP-29.1.1.
    pub(crate) fn is_alive_reply(node: &mut MessageNode, alive: bool) -> Pid {
        // SAFETY: the is-alive signal's constructor initialized the owned node and its tail.
        let requester = unsafe { node.is_alive_response(alive) };
        Pid::from_internal(requester)
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sync_suspend_reply), OTP-29.1.1.
    pub(crate) fn sync_suspend_data(
        node: &mut MessageNode,
        result: impl FnOnce(bool) -> Option<Term>,
    ) -> (Term, Pid) {
        debug_assert!(matches!(node.payload, Signal::SyncSuspend));
        // SAFETY: send_sync_suspend created this signal with an inline reply tuple and request
        // metadata, and the handler owns its node.
        let (message, requester) = unsafe { node.sync_suspend_reply(result) };
        (message, Pid::from_internal(requester))
    }
}

// Port of erts/emulator/beam/erl_message.c (ErtsChangeOffHeapMessageQueue), OTP-29.1.1.
#[repr(C)]
struct ErtsChangeOffHeapMessageQueue {
    pid: Term,
    lop: ErtsThrPrgrLaterOp,
}

pub(in crate::process) fn schedule_msgq_off_heap(scheduler: &Scheduler, pid: Pid) {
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
    scheduler.erts_schedule_thr_prgr_later_op(change_off_heap_msgq, data.as_ptr().cast(), lop);
}

// Port of erts/emulator/beam/erl_message.c (change_off_heap_msgq) and
// erl_proc_sig_queue.c (erts_proc_sig_send_move_msgq_off_heap), OTP-29.1.1.
fn change_off_heap_msgq(data: *mut ()) {
    let data = NonNull::new(data.cast::<ErtsChangeOffHeapMessageQueue>()).expect("later op data");
    // SAFETY: only the scheduled operation uses this allocation, which its caller initialized.
    let pid = Pid::from_term(unsafe { data.as_ref().pid }).expect("internal pid");
    let _ = crate::erts_proc_sig_send_from(
        Term::atom(arinsal_term::atoms::SYSTEM),
        pid,
        Signal::MoveMsgqOffHeap(None),
    );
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
pub(in crate::process) fn exit_signal_data(
    fragment: &arinsal_term::message::FragmentMut<'_>,
) -> arinsal_term::message::ExitSignalData {
    // SAFETY: GEN_EXIT is published only after constructing ErtsExitSignalData in the tail.
    unsafe { fragment.exit_signal_data() }
}
