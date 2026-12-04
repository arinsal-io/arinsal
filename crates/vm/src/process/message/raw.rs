//! Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_message.c (change_off_heap_msgq), OTP-29.1.1.

use super::{MessageNode, erts_try_alloc_message_on_heap_fields};
use crate::Process;
use crate::proc_create::raw::ErtsPSD;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_sched::{ErtsThrPrgrLaterOp, Pid, ProcRef, Scheduler, Signal, psflg};
use arinsal_term::{ProcessHeap, Term};
use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::sync::atomic::AtomicPtr;

/// Run the on-heap allocation under MAIN. Preserve the state read that selects
/// the fragment layout when the receiver's heap is unavailable.
// Port of erts/emulator/beam/erl_process.h:2879 (erts_alloc_message_heap_state) and
// erl_message.c:622 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(in crate::process) fn erts_alloc_message_heap_state(
    receiver: &ProcRef<Process>,
    current: Option<*mut Process>,
    state: &mut u32,
    words: usize,
    on_heap: impl FnOnce(&mut ProcessHeap, &mut AtomicPtr<ErtsPSD>),
) -> bool {
    let initial_state = *state;
    if initial_state & (psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) != 0 {
        return false;
    }
    let try_on_heap = |c_p: *mut Process, locked_state| {
        *state = locked_state;
        // SAFETY: the caller holds MAIN for a self-send and the try-lock holds it otherwise.
        // Neither field borrow can outlive the allocation.
        unsafe {
            if !erts_try_alloc_message_on_heap_fields(
                &(*c_p).heap,
                locked_state & !psflg::OFF_HEAP_MSGQ,
                words,
            ) {
                return false;
            }
            on_heap(&mut (*c_p).heap, &mut (*c_p).psd);
        }
        true
    };
    if let Some(c_p) = current {
        try_on_heap(c_p, initial_state)
    } else {
        arinsal_sched::erts_proc_trylock_main(receiver, |p, state| try_on_heap(p.as_ptr(), state))
            .unwrap_or(false)
    }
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

pub(in crate::process) fn schedule_msgq_off_heap(scheduler: &Scheduler<crate::Process>, pid: Pid) {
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
    let scheduler = crate::erl_init::erts_runtime()
        .expect("message queue change runs in the runtime")
        .scheduler()
        .expect("message queue change runs on a scheduler");
    let _ = scheduler.signal_null_sender(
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
