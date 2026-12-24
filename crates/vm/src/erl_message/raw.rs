//! Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_message.c (change_off_heap_msgq), OTP-29.1.1.

use super::{HeapFactory, MessageHp, MessageNode, erts_try_alloc_message_on_heap_fields};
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

    /// Copy the message, then each of `rest` (the sequential-trace token of a send; the alias
    /// and token of an alternative-action signal), at the cursor returned by heap allocation,
    /// advancing it as `copy_struct(..., &hp, ohp)` advances `hp`.
    // Port of erts/emulator/beam/erl_message.c:815-821,857-863 (erts_send_message) and
    // erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    // The copies are code of the sending function itself, so this has no frame of its own.
    #[inline(always)]
    pub(crate) fn copy_message<const N: usize>(
        &mut self,
        value: Term,
        words: usize,
        rest: [(Term, usize); N],
        literals: &LiteralAreas,
    ) -> (Term, [Term; N]) {
        let mut hp = self.hp;
        let heap = self.heap();
        // `if (is_not_immed(message)) copy_struct_litopt(...)`; `if (is_immed(stoken)) token =
        // stoken; else copy_struct(...)`: an immediate is neither sized nor copied.
        // SAFETY: the caller measured all live terms, and allocation reserved their total
        // size on the receiver's young heap under MAIN.
        let copied = unsafe {
            let value = if value.is_immed() {
                value
            } else {
                arinsal_term::raw::copy_struct_litopt_at(value, words, &mut hp, heap, literals)
            };
            let rest = rest.map(|(term, words)| {
                if term.is_immed() {
                    term
                } else {
                    arinsal_term::raw::copy_struct_at(term, words, &mut hp, heap)
                }
            });
            (value, rest)
        };
        self.hp = hp;
        copied
    }

    /// The `try_on_heap` test but for the room.
    #[inline(always)]
    pub(super) fn takes_messages(&mut self, state: arinsal_term::PsFlg) -> bool {
        erts_try_alloc_message_on_heap_fields(self.heap(), state, 0)
    }

    /// Copy the message to the free words of the heap in one pass and reserve what it took;
    /// `None` when it has to be sized first. Returns the copy and its words.
    // Beyond erts (docs/runtime/one-pass-message-copy.md).
    #[inline(always)]
    pub(super) fn copy_in_one_pass(
        &mut self,
        value: Term,
        literals: &LiteralAreas,
    ) -> Option<(Term, usize)> {
        let heap = self.heap();
        // One word stays free, as `HEAP_LIMIT - HEAP_TOP > sz` of a reservation leaves it.
        let free = heap.halloc_words_left()?.checked_sub(1)?;
        // SAFETY: the words above the heap top are free, and MAIN is held.
        let (copy, words) = unsafe {
            arinsal_term::raw::copy_struct_one_pass(value, heap.abi.htop, free, literals)?
        };
        self.reserve(words);
        Some((copy, words))
    }

    /// The reservation of `sz` words: `hp = HEAP_TOP(pp); HEAP_TOP(pp) = hp + sz`.
    // Port of erts/emulator/beam/erl_message.c:643-650 (erts_try_alloc_message_on_heap),
    // OTP-29.1.1.
    #[inline(always)]
    fn reserve(&mut self, sz: usize) {
        let heap = self.heap();
        let hp = arinsal_term::raw::heap_only_alloc(&mut heap.abi.htop, sz);
        crate::trace_bp::adjust_memory_break(&mut heap.abi.psd, -(sz as i64));
        self.hp = hp;
    }

    /// `HRelease(rp, alloc_end_hp, end_hp)`: give back the words of this `words`-word
    /// reservation past its first `used`, before anything is written at the cursor.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn hrelease(&mut self, words: usize, used: usize) {
        let (alloc_end_hp, end_hp) = (self.hp.wrapping_add(words), self.hp.wrapping_add(used));
        arinsal_term::HeapAlloc::hrelease(self.heap(), alloc_end_hp, end_hp);
    }

    /// The info tuple of an alternative-action signal at the cursor, past the copies:
    /// `itpl = hp; itpl[++ix] = from; itpl[++ix] = msg_copy; [to_copy]; [token_copy];
    /// itpl[0] = make_arityval(ix)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_altact_msg), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn altact_info(
        &mut self,
        from: Term,
        msg: Term,
        alias: Option<Term>,
        token: Option<Term>,
    ) -> Term {
        let itpl = self.hp;
        let mut ix = 0;
        // SAFETY: the caller reserved `1 + 2 + alias + token` words for the tuple after the
        // copies at the cursor, on the receiver's young heap under MAIN; nothing reads them
        // before the signal is queued.
        unsafe {
            ix += 1;
            itpl.add(ix).write(from.word());
            ix += 1;
            itpl.add(ix).write(msg.word());
            if let Some(to) = alias {
                ix += 1;
                itpl.add(ix).write(to.word());
            }
            if let Some(token) = token {
                ix += 1;
                itpl.add(ix).write(token.word());
            }
            itpl.write(arinsal_term::raw::make_arityval(ix));
        }
        self.hp = itpl.wrapping_add(1 + ix);
        arinsal_term::raw::make_boxed(itpl)
    }

    /// Build in the reserved block and release unused words.
    pub(crate) fn build<R>(
        &mut self,
        words: usize,
        build: impl FnOnce(&mut HeapFactory) -> R,
    ) -> R {
        let hp = self.hp;
        // SAFETY: allocation advanced the young heap top by words, and MAIN is still held.
        unsafe { HeapFactory::with_process_heap_at(self.heap(), hp, words, build) }
    }

    /// Initialize the message factory from the reserved block and undo it on failure.
    // Port of erts/emulator/beam/erl_message.c:1248-1277 (erts_factory_message_create), OTP-29.1.1.
    pub(crate) fn build_factory<R>(
        &mut self,
        words: usize,
        build: impl FnOnce(&mut HeapFactory) -> Option<R>,
    ) -> Option<R> {
        let hp = self.hp;
        // SAFETY: allocation advanced the young heap top by words, and MAIN is still held.
        unsafe { HeapFactory::with_process_factory(self.heap(), hp, words, build) }
    }
}

/// The first half of `erts_try_alloc_message_on_heap`: the receiver's heap with MAIN held
/// (`*plp & ERTS_PROC_LOCK_MAIN`) or taken by trylock (`*plp |= ERTS_PROC_LOCK_MAIN`).
/// `None` when it is volatile or its owner uses it.
// Port of erts/emulator/beam/erl_message.c:622 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(super) fn try_lock_receiver_heap<'p>(
    pp: &'p ProcRef,
    psp: &mut arinsal_term::PsFlg,
    plp: &mut crate::ErtsProcLocks,
) -> Option<OnHeap<'p>> {
    if psp.intersects(psflg::OFF_HEAP_MSGQ | psflg::VOLATILE_HEAP) {
        std::hint::cold_path();
        return None;
    }
    let main = if *plp & crate::ERTS_PROC_LOCK_MAIN != 0 {
        None
    } else {
        let main = pp.try_lock_main()?;
        *psp = pp.proc_state().read_nob();
        *plp |= crate::ERTS_PROC_LOCK_MAIN;
        Some(main)
    };
    Some(OnHeap {
        c_p: pp.ptr().task_ptr(),
        hp: std::ptr::null_mut(),
        _main: main,
    })
}

/// The second half of `erts_try_alloc_message_on_heap`: reserve `sz` words on the young heap
/// `try_lock_receiver_heap` found; otherwise, or when the heap is volatile, has GC disabled or
/// lacks room, `in_message_fragment`. A MAIN taken there that is of no use is released again
/// (`*plp &= ~ERTS_PROC_LOCK_MAIN`).
// Port of erts/emulator/beam/erl_message.c:622 (erts_try_alloc_message_on_heap), OTP-29.1.1.
#[inline]
pub(super) fn alloc_message_on<'p>(
    on_heap: Option<OnHeap<'p>>,
    psp: &arinsal_term::PsFlg,
    plp: &mut crate::ErtsProcLocks,
    sz: usize,
) -> (MessageNode, MessageHp<'p>) {
    if let Some(mut on_heap) = on_heap {
        if erts_try_alloc_message_on_heap_fields(on_heap.heap(), *psp, sz) {
            on_heap.reserve(sz);
            return (crate::erts_alloc_message(0), MessageHp::OnHeap(on_heap));
        }
        if on_heap._main.is_some() {
            *plp &= !crate::ERTS_PROC_LOCK_MAIN;
        }
    }
    // in_message_fragment: the state may have turned off-heap under a MAIN taken here.
    super::in_message_fragment(sz, psp.intersects(psflg::OFF_HEAP_MSGQ))
}

// Fuse erl_message.c:erts_queue_message with the empty-middle-queue case of
// erl_proc_sig_queue.c:erts_proc_sig_fetch__ for an immediate inet caller.
pub(crate) fn deliver_immediate_inet(
    receiver: &ProcRef,
    from: Term,
    words: usize,
    build: impl FnOnce(&mut HeapFactory) -> Option<Term>,
) -> Option<i32> {
    let main = receiver.try_lock_main()?;
    let state = receiver.proc_state().read_nob();
    if state.intersects(psflg::EXITING | psflg::OFF_HEAP_MSGQ | psflg::SIG_IN_Q | psflg::SIG_Q)
        || receiver.has_buffers()
        || !receiver.sig_qs_cont_is_empty(&main)
        || crate::trace::is_c_p_traced_fl(receiver, crate::trace::RECEIVE)
        // `last_calls` shows that the port BIF fetched the reply on its return.
        || crate::trace::saves_calls(receiver.psd())
    {
        return None;
    }

    let c_p = receiver.ptr().task_ptr();
    // SAFETY: MAIN covers the heap. This scheduler is executing the receiver's
    // driver callback with MAIN temporarily released by the immediate call.
    let heap = unsafe { &(*c_p).heap };
    // Queue-length events belong to the normal fetch, after driver schedule-out tracing.
    if !crate::natives::erts_debug::long_msgq_ignores_next(&heap.abi.sig_qs)
        || !erts_try_alloc_message_on_heap_fields(heap, state, words)
    {
        return None;
    }
    let mut locks = crate::ERTS_PROC_LOCK_MAIN;
    let Some((mut msg, term, hp)) =
        super::Message::erts_factory_message_create(Some(receiver), &mut locks, words, build)
    else {
        return Some(-1);
    };
    let fields = msg.message_words_mut();
    fields.term = term;
    fields.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
    msg.set_from(from);
    drop(hp);
    // SAFETY: MAIN covers the private queue. A signal sent before this one has its in-queue bit
    // in the state read above, so none is overtaken without MSGQ.
    unsafe {
        let queue = &mut (*c_p).heap.abi.sig_qs;
        queue.flags &= !crate::receive::FS_NON_FETCH_CNT_MASK;
        *queue.unfetched.get_mut() = 0;
        crate::erl_proc_sig_queue::queues::MessageQueueList::new(queue).push_back(msg);
    }
    Some(1)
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
