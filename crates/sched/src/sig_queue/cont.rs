//! The middle signal queue: `c_p->sig_qs.cont` and `c_p->sig_qs.cont_last` of the process
//! prefix, the signals fetched from the outer queue and not handled yet.
//!
//! Port of erts/emulator/beam/erl_message.h (`ErtsSignalPrivQueues.cont`/`cont_last`) and the
//! middle-queue handling of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_fetch__,
//! save_delayed_nm_signal, erts_proc_sig_handle_incoming), OTP-29.1.1.
//!
//! The words are the process struct's own: a view is made from `&mut c_p->sig_qs` at its fixed
//! offset, as erts reads `c_p->sig_qs.cont`; there is no second copy and no pointer to them.
//! `cont_last` is erts' `ErtsMessage **`: `&sig_qs.cont` when the queue is empty, else the
//! `next` field of the last node. erts keeps no length of this queue; neither does the view.

use std::marker::PhantomData;
use std::ptr::NonNull;

use arinsal_term::ErtsSignalPrivQueues;

use super::raw;
use super::{Iter, IterMut, OwnedSignal, RecvMarker, SignalHost, SignalNode, SignalQueue};

/// The borrow the views of a process's middle queue hold: a zero-sized field of the process
/// next to its prefix, so the nodes a view lends stay apart from borrows of the rest of the
/// prefix (the collector roots the messages of the middle queue while it rewrites the heap).
#[derive(Debug, Default)]
pub struct SigContToken(());

/// `c_p->sig_qs.cont`, for change.
pub struct SigCont<'a, T: SignalHost> {
    qs: NonNull<ErtsSignalPrivQueues>,
    _queue: PhantomData<(&'a mut SigContToken, &'a mut T)>,
}

/// `c_p->sig_qs.cont`, read only.
pub struct SigContRef<'a, T: SignalHost> {
    qs: &'a ErtsSignalPrivQueues,
    _queue: PhantomData<&'a T>,
}

impl<'a, T: SignalHost> SigContRef<'a, T> {
    /// The middle queue of `qs`.
    #[inline(always)]
    pub fn new(qs: &'a ErtsSignalPrivQueues) -> Self {
        Self {
            qs,
            _queue: PhantomData,
        }
    }

    /// `!c_p->sig_qs.cont`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.qs.cont == 0
    }

    /// The first signal; `None` when the queue is empty or its first node is host-overlaid.
    pub fn front(&self) -> Option<&'a T> {
        OwnedSignal::value_of(raw::privq_cont::<T>(NonNull::from(self.qs)).cont?)
    }
}

impl<'a, T: SignalHost> SigCont<'a, T> {
    /// The middle queue of `qs`; `token` is the process's borrow of it, held for `'a`.
    #[inline(always)]
    pub fn new(qs: &mut ErtsSignalPrivQueues, token: &'a mut SigContToken) -> Self {
        let _ = token;
        Self {
            qs: NonNull::from(qs),
            _queue: PhantomData,
        }
    }

    fn q(&self) -> &raw::PrivQCont<T> {
        raw::privq_cont(self.qs)
    }

    fn q_mut(&mut self) -> &mut raw::PrivQCont<T> {
        raw::privq_cont_mut(self.qs)
    }

    /// Anchor the empty queue where it stays: `cont = NULL; cont_last = &cont`.
    // Port of erts/emulator/beam/erl_process.c:12725-12726 (erl_create_process), OTP-29.1.1.
    pub fn init_in_place(&mut self) {
        let q = self.q_mut();
        debug_assert!(q.cont.is_none(), "the middle queue is anchored while empty");
        q.cont_last = &raw mut q.cont;
    }

    /// `!c_p->sig_qs.cont`.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.q().cont.is_none()
    }

    /// The first signal; `None` when the queue is empty or its first node is host-overlaid (a
    /// monitor half queued as the signal itself, which has no value to lend before it is taken
    /// out).
    #[inline(always)]
    pub fn front(&self) -> Option<&T> {
        OwnedSignal::value_of(self.q().cont?)
    }

    /// Link an allocated node at the end: `*cont_last = sig; cont_last = &sig->next`.
    #[inline]
    pub fn push_back_node(&mut self, signal: OwnedSignal<T>) {
        let node = signal.into_raw();
        let q = self.q_mut();
        debug_assert!(!q.cont_last.is_null(), "the middle queue is anchored");
        raw::store_next(q.cont_last, Some(node));
        q.cont_last = raw::next_field(node);
    }

    /// Restore a delayed signal at the front.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:420-430 (save_delayed_nm_signal:
    // `sig->next = c_p->sig_qs.cont; c_p->sig_qs.cont = sig; if (cont_last == &cont)
    // cont_last = &sig->next`), OTP-29.1.1.
    pub fn push_front_node(&mut self, signal: OwnedSignal<T>) {
        let node = signal.into_raw();
        let q = self.q_mut();
        let first = q.cont.take();
        raw::store_next(raw::next_field(node), first);
        q.cont = Some(node);
        if first.is_none() {
            q.cont_last = raw::next_field(node);
        }
    }

    /// Unlink the first node; an emptied queue gets `cont_last = &cont` back.
    #[inline]
    fn pop_front_node(&mut self) -> Option<NonNull<SignalNode<T>>> {
        let q = self.q_mut();
        let first = q.cont?;
        let next = raw::take_next(first);
        q.cont = next;
        if next.is_none() {
            q.cont_last = &raw mut q.cont;
        }
        Some(first)
    }

    /// Take the first signal out.
    #[inline]
    pub fn pop_front_signal(&mut self) -> Option<OwnedSignal<T>> {
        self.pop_front_node().map(raw::owned_signal)
    }

    /// Splice the whole of `other` onto the end, leaving it empty (erts_proc_sig_fetch__:
    /// `*sig_qs.cont_last = sig_inq.first; sig_qs.cont_last = sig_inq.last`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1382-1383 and 1427-1428, OTP-29.1.1.
    #[inline]
    pub fn append(&mut self, other: &mut SignalQueue<T>) {
        let Some((first, last)) = other.take_chain() else {
            return;
        };
        let q = self.q_mut();
        raw::store_next(q.cont_last, Some(first));
        q.cont_last = raw::next_field(last);
    }

    /// Free every signal, receive markers excepted (they belong to their block), and leave the
    /// queue empty and anchored.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_cleanup_queues), OTP-29.1.1.
    pub fn clear(&mut self) {
        while let Some(node) = self.pop_front_node() {
            if !RecvMarker::is_marker_node(node) {
                drop(raw::owned_signal(node));
            }
        }
    }

    /// Signals first to last.
    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            node: self.q().cont,
            _queue: PhantomData,
        }
    }

    /// Signals first to last, mutably, for as long as the view's borrow.
    pub fn into_iter_mut(self) -> IterMut<'a, T> {
        IterMut {
            node: self.q().cont,
            _queue: PhantomData,
        }
    }
}
