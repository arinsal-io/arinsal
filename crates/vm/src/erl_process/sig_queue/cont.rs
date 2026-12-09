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
use super::{
    ErtsSignalInQueue, InqField, NextField, NodePtr, OwnedSignal, RecvMarker, Sig, SignalHost,
    SignalNode,
};

/// `ErtsSavedNMSignals` for one call to `erts_proc_sig_handle_incoming`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (save_delayed_nm_signal), OTP-29.1.1.
pub struct SavedNMSignals<T: SignalHost> {
    first: Option<NodePtr>,
    last: Option<NodePtr>,
    _signals: PhantomData<T>,
}

impl<T: SignalHost> Default for SavedNMSignals<T> {
    fn default() -> Self {
        Self {
            first: None,
            last: None,
            _signals: PhantomData,
        }
    }
}

impl<T: SignalHost> SavedNMSignals<T> {
    /// Save an unlinked signal on the chain restored at the end of this pass.
    pub fn push(&mut self, signal: OwnedSignal<T>) {
        debug_assert!(arinsal_term::message::sigtag::is_signal(signal.tag()));
        let node = raw::into_node(signal);
        Sig::store_next(Sig::next_field(node), None);
        Sig::set_mlenoffs(node, 0);
        Sig::set_specific(node, InqField::NULL);
        if let Some(first) = self.first {
            let previous = self.last.map_or(first, |node| {
                Sig::load_next(Sig::next_field(node)).expect("the delayed chain has a tail")
            });
            let next = Sig::next_field(previous);
            Sig::store_next(next, Some(node));
            Sig::set_specific(previous, next);
            self.last = Some(previous);
        } else {
            self.first = Some(node);
        }
    }
}

impl<T: SignalHost> Drop for SavedNMSignals<T> {
    fn drop(&mut self) {
        let mut node = self.first;
        while let Some(current) = node {
            node = Sig::take_next(current);
            drop(raw::owned_signal::<T>(current));
        }
    }
}

/// `c_p->sig_qs.cont`, for change.
pub struct SigCont<'a, T: SignalHost> {
    qs: NonNull<ErtsSignalPrivQueues>,
    _queue: PhantomData<(&'a mut ErtsSignalPrivQueues, &'a mut T)>,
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
        raw::value_of(raw::privq_cont(NonNull::from(self.qs)).cont?)
    }

    /// `c_p->sig_qs.first || c_p->sig_qs.cont`: a signal in the inner or middle queue.
    // Port of erts/emulator/beam/erl_process_dump.c (dump_process_info), OTP-29.1.1.
    pub fn privqs_nonempty(&self) -> bool {
        raw::privq_inner(self.qs).first.is_some()
            || raw::privq_cont(NonNull::from(self.qs)).cont.is_some()
    }

    /// `ERTS_FOREACH_SIG_PRIVQS(c_p, mp, CODE)`: `f` on each node of the inner queue
    /// (`sig_qs.first`), then on each node of the middle queue (`sig_qs.cont`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_FOREACH_SIG_PRIVQS), OTP-29.1.1.
    pub fn foreach_sig_privqs(&self, mut f: impl FnMut(NonNull<SignalNode<T>>)) {
        let heads = [
            raw::privq_inner(self.qs).first,
            raw::privq_cont(NonNull::from(self.qs)).cont,
        ];
        for mut next in heads {
            while let Some(node) = next {
                next = Sig::load_next(Sig::next_field(node));
                f(raw::typed(node));
            }
        }
    }

    /// Count private queue signals up to the ordinary GC size check's limits.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2031 (erts_proc_sig_privqs_len), OTP-29.1.1.
    pub fn private_queue_len(&self, max_sigs: usize, max_nmsigs: usize) -> Option<usize> {
        let queue = raw::privq_cont(NonNull::from(self.qs));
        let max_sigs = max_sigs as isize;
        let mut len = self.qs.mq_len;
        if len > max_sigs {
            return None;
        }
        len += queue.mlenoffs;
        let mut next = queue.nmsigs_next;
        let mut nmsigs = 0;
        while !next.is_null() {
            let sig = Sig::load_next(next).expect("nmsigs.next names a signal");
            len += Sig::mlenoffs(sig) + 1;
            nmsigs += 1;
            if len > max_sigs || nmsigs > max_nmsigs {
                return None;
            }
            next = Sig::specific(sig);
        }
        usize::try_from(len).ok()
    }
}

impl<'a, T: SignalHost> SigCont<'a, T> {
    /// The middle queue of `qs` (`c_p->sig_qs`).
    #[inline(always)]
    pub fn new(qs: &'a mut ErtsSignalPrivQueues) -> Self {
        Self::from_bound(NonNull::from(qs))
    }

    #[inline(always)]
    pub(super) fn from_bound(qs: NonNull<ErtsSignalPrivQueues>) -> Self {
        Self {
            qs,
            _queue: PhantomData,
        }
    }

    fn q(&self) -> &raw::PrivQCont {
        raw::privq_cont(self.qs)
    }

    fn q_mut(&mut self) -> &mut raw::PrivQCont {
        raw::privq_cont_mut(self.qs)
    }

    /// Anchor the empty queue where it stays: `cont = NULL; cont_last = &cont`.
    // Port of erts/emulator/beam/erl_process.c:12725-12726 (erl_create_process), OTP-29.1.1.
    pub fn init_in_place(&mut self) {
        let q = self.q_mut();
        debug_assert!(q.cont.is_none(), "the middle queue is anchored while empty");
        q.cont_last = InqField::head(&mut q.cont);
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
        raw::value_of(self.q().cont?)
    }

    /// `&c_p->sig_qs.cont`.
    pub fn first_field(&mut self) -> NextField {
        NextField(InqField::head(&mut self.q_mut().cont))
    }

    /// `c_p->sig_qs.nmsigs.next`.
    pub fn next_non_message(&self) -> Option<NextField> {
        let next = self.q().nmsigs_next;
        (!next.is_null()).then_some(NextField(next))
    }

    /// The field and signal selected by `nmsigs.next`.
    #[inline]
    pub fn next_nm_sig(&self) -> Option<(NextField, NonNull<SignalNode<T>>)> {
        let field = self.next_non_message()?;
        let sig = Sig::load_next(field.0).expect("nmsigs.next names a signal");
        Some((field, raw::typed(sig)))
    }

    /// Whether the receive tracing cursor names an already-handled receive marker.
    pub fn handled_marker_at(&self, at: NextField) -> bool {
        Sig::load_next(at.0).is_some_and(raw::handled_marker)
    }

    /// Read the next non-message signal's tag and add the run before it to `mq_len`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6320-6334 (erts_proc_sig_handle_incoming),
    // OTP-29.1.1.
    #[inline]
    pub fn account_next_nm_sig(&mut self) -> Option<(NextField, NonNull<SignalNode<T>>, usize)> {
        let (field, typed) = self.next_nm_sig()?;
        let sig: NodePtr = typed.cast();
        let tag = Sig::tag(sig);
        let count = Sig::mlenoffs(sig);
        debug_assert!(count >= 0);
        raw::privq_inner_mut(self.qs.as_ptr()).len += count as usize;
        Some((field, typed, tag))
    }

    /// Account the remaining message prefix at the end of a pass and reset its offset.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7048-7088 (erts_proc_sig_handle_incoming),
    // OTP-29.1.1.
    #[inline]
    pub fn account_message_run(&mut self) {
        let q = self.q_mut();
        let count = if let Some(sig) = (!q.nmsigs_next.is_null())
            .then(|| Sig::load_next(q.nmsigs_next).expect("nmsigs.next names a signal"))
        {
            let count = Sig::mlenoffs(sig);
            Sig::set_mlenoffs(sig, 0);
            count
        } else {
            std::mem::take(&mut q.mlenoffs)
        };
        debug_assert!(count >= 0);
        raw::privq_inner_mut(self.qs.as_ptr()).len += count as usize;
    }

    /// Update the accounting offset for the current message run.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (inc_converted_msgs_len, handle_msg_tracing).
    pub fn change_mlenoffs(&mut self, amount: isize) {
        let q = self.q_mut();
        if q.nmsigs_next.is_null() {
            q.mlenoffs += amount;
        } else {
            let sig = Sig::load_next(q.nmsigs_next).expect("nmsigs.next names a signal");
            Sig::set_mlenoffs(sig, Sig::mlenoffs(sig) + amount);
        }
    }

    /// Account one traced message before it is spliced into the inner queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_msg_tracing).
    pub fn account_traced_message(&mut self) {
        raw::privq_inner_mut(self.qs.as_ptr()).len += 1;
    }

    /// `remove_middleq_sig` when an external message cannot be decoded while being traced.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_msg_tracing).
    pub fn remove_message(&mut self, field: NextField) {
        let q = self.q_mut();
        let node = Sig::load_next(field.0).expect("the message being traced");
        let next = Sig::next_field(node);
        if q.cont_last == next {
            q.cont_last = field.0;
        }
        if q.nmsigs_next == next {
            q.nmsigs_next = field.0;
        }
        if q.nmsigs_last == next {
            q.nmsigs_last = field.0;
        }
        let following = Sig::take_next(node);
        Sig::store_next(field.0, following);
        drop(raw::owned_signal::<T>(node));
    }

    /// Link a message at the former signal position.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_msg, inc_converted_msgs_len).
    pub fn insert_converted_message(
        &mut self,
        field: NextField,
        message: OwnedSignal<T>,
        traced: bool,
    ) {
        let node = raw::into_node(message);
        self.insert_messages(field, node, Sig::next_field(node), 1, traced);
    }

    /// Link the prepared nodedown messages as one batch at the former signal position.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_msgs, insert_messages), OTP-29.1.1.
    pub(crate) fn insert_converted_messages(
        &mut self,
        field: NextField,
        messages: &mut ErtsSignalInQueue,
        traced: bool,
    ) {
        debug_assert!(!messages.has_non_messages());
        let first = messages
            .first_node()
            .expect("at least one converted message");
        self.insert_messages(field, first, messages.last, messages.mlenoffs, traced);
        messages.reset();
    }

    fn insert_messages(
        &mut self,
        field: NextField,
        first: NodePtr,
        next: InqField,
        count: isize,
        traced: bool,
    ) {
        let q = self.q_mut();
        let following = Sig::load_next(field.0);
        Sig::store_next(next, following);
        Sig::store_next(field.0, Some(first));
        if q.cont_last == field.0 {
            q.cont_last = next;
        }
        if q.nmsigs_next == field.0 {
            q.nmsigs_next = next;
        }
        if q.nmsigs_last == field.0 {
            q.nmsigs_last = next;
        }
        self.inc_converted_msgs_len(count, traced);
    }

    /// Replace the selected non-message signal with the message `msg` and give the signal
    /// back. The signal must still be the one selected by `nmsigs.next`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (convert_to_msg), OTP-29.1.1.
    pub fn convert_to_msg(
        &mut self,
        sig: NonNull<SignalNode<T>>,
        msg: OwnedSignal<T>,
        traced: bool,
    ) -> OwnedSignal<T> {
        let field = NextField(self.q_mut().nmsigs_next);
        let sig = self.remove_nm_sig(sig, None);
        self.insert_converted_message(field, msg, traced);
        sig
    }

    /// Convert the selected non-message signal in place and advance the cursor.
    /// The signal must still be the one selected by `nmsigs.next`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3856-3870
    // (convert_prepared_sig_to_msg_attached), OTP-29.1.1.
    #[inline]
    pub fn convert_prepared_sig_to_msg(
        &mut self,
        sig: NonNull<SignalNode<T>>,
        words: arinsal_term::message::MessageWords,
        traced: bool,
    ) {
        let node: NodePtr = sig.cast();
        let q = self.q_mut();
        debug_assert_eq!(Sig::load_next(q.nmsigs_next), Some(node));
        q.nmsigs_next = Sig::specific(node);
        OwnedSignal::<T>::convert_to_message_of(sig, words);
        self.inc_converted_msgs_len(1, traced);
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (inc_converted_msgs_len), OTP-29.1.1.
    fn inc_converted_msgs_len(&mut self, count: isize, traced: bool) {
        if traced {
            self.change_mlenoffs(count);
        } else {
            raw::privq_inner_mut(self.qs.as_ptr()).len += count as usize;
        }
    }

    /// Advance `nmsigs.next` past a receive marker which enters the logical inner queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_RECV_MARK).
    pub fn handle_recv_marker(&mut self, sig: NonNull<SignalNode<T>>, marker: &mut RecvMarker) {
        let sig: NodePtr = sig.cast();
        let q = self.q_mut();
        let field = q.nmsigs_next;
        debug_assert_eq!(Sig::load_next(field), Some(sig));
        marker.prev_next = field;
        marker.in_msgq = 1;
        q.nmsigs_next = Sig::specific(sig);
    }

    /// Finish a handling pass, clearing the non-message tail if the cursor is exhausted.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7013, 7086, 7477
    // (erts_proc_sig_handle_incoming, erts_proc_sig_handle_exit), OTP-29.1.1.
    #[inline]
    pub fn finish_non_messages(&mut self) -> bool {
        let q = self.q_mut();
        if !q.nmsigs_next.is_null() {
            return false;
        }
        q.nmsigs_last = InqField::NULL;
        true
    }

    /// Splice the handled prefix of `cont` into the inner queue. The boundary is the first
    /// untraced message, the next non-message signal, or `cont_last` at the end.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6980-7112 (erts_proc_sig_handle_incoming,
    // stop) and :5329-5340 (handle_process_info), OTP-29.1.1.
    #[inline]
    pub fn splice_to_inner(&mut self, traced: Option<NextField>) {
        let qs = self.qs.as_ptr();
        let q = self.q_mut();
        let cont = InqField::head(&mut q.cont);
        let inner = raw::privq_inner_mut(qs);
        if inner.save == cont {
            inner.save = inner.last;
        }
        let boundary = match traced {
            Some(field) => field.0,
            None if !q.nmsigs_next.is_null() => q.nmsigs_next,
            None => {
                // erl_proc_sig_queue.c:7083-7112: the whole middle queue joins the inner
                // queue and its last link already points to NULL.
                if q.cont_last != cont {
                    raw::set_marker_prev_next(q.cont, inner.last);
                    Sig::store_next(inner.last, q.cont);
                    inner.last = q.cont_last;
                    q.cont_last = cont;
                    q.cont = None;
                }
                return;
            }
        };
        if boundary == cont {
            return;
        }
        raw::set_marker_prev_next(q.cont, inner.last);
        Sig::store_next(inner.last, q.cont);
        inner.last = boundary;
        q.cont = Sig::load_next(boundary);
        Sig::store_next(boundary, None);
        if q.nmsigs_next == boundary {
            q.nmsigs_next = cont;
        }
        if q.nmsigs_last == boundary {
            q.nmsigs_last = cont;
        }
        if q.cont.is_none() {
            q.cont_last = cont;
        }
    }

    /// Unlink the selected non-message signal, leaving its preceding run where it is. For
    /// the first yield of an adjustment signal, its last marker takes the signal's place.
    /// The signal must still be the one selected by `nmsigs.next`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (remove_nm_sig, remove_middleq_sig,
    // insert_adj_msgq_yield_markers), OTP-29.1.1.
    #[inline]
    pub fn remove_nm_sig(
        &mut self,
        sig: NonNull<SignalNode<T>>,
        last: Option<&mut RecvMarker>,
    ) -> OwnedSignal<T> {
        let sig: NodePtr = sig.cast();
        let q = self.q_mut();
        let field = q.nmsigs_next;
        debug_assert_eq!(Sig::load_next(field), Some(sig));
        let next = Sig::next_field(sig);
        q.nmsigs_next = Sig::specific(sig);
        let following = Sig::load_next(next);
        let link = if let Some(marker) = last {
            let node = marker.signal();
            marker.prev_next = field;
            marker.in_msgq = 1;
            marker.in_sigq = 1;
            Sig::store_next(field, Some(node));
            Sig::next_field(node)
        } else {
            field
        };
        if q.cont_last == next {
            q.cont_last = link;
        }
        if q.nmsigs_next == next {
            q.nmsigs_next = link;
        }
        if q.nmsigs_last == next {
            q.nmsigs_last = link;
        }
        Sig::store_next(link, following);
        raw::owned_signal(sig)
    }

    /// Link an allocated node at the end: `*cont_last = sig; cont_last = &sig->next`. A
    /// non-message signal (a receive marker) is chained after `nmsigs.last` and takes the
    /// trailing messages as its `mlenoffs`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4324-4344 (recv_marker_insert: "Insert in
    // (middle) signal queue"), OTP-29.1.1.
    #[inline]
    pub fn push_back_node(&mut self, signal: OwnedSignal<T>) {
        self.link_last(raw::into_node(signal));
    }

    /// Link a receive marker at the end (`recv_marker_insert`: "Insert in (middle) signal
    /// queue").
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4324-4344 (recv_marker_insert),
    // OTP-29.1.1.
    pub fn push_back_marker(&mut self, marker: NodePtr) {
        debug_assert!(RecvMarker::is_marker_node(marker));
        self.link_last(marker);
    }

    #[inline(always)]
    fn link_last(&mut self, node: NodePtr) {
        let nmsig = arinsal_term::message::sigtag::is_signal(Sig::tag(node));
        let q = self.q_mut();
        debug_assert!(!q.cont_last.is_null(), "the middle queue is anchored");
        if nmsig {
            Sig::set_specific(node, InqField::NULL);
            if q.nmsigs_last.is_null() {
                debug_assert!(q.nmsigs_next.is_null());
                q.nmsigs_next = q.cont_last;
            } else {
                let lsig = raw::deref_field(q.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(Sig::specific(lsig).is_null());
                Sig::set_specific(lsig, q.cont_last);
            }
            q.nmsigs_last = q.cont_last;
            Sig::set_mlenoffs(node, q.mlenoffs);
            q.mlenoffs = 0;
        } else {
            q.mlenoffs += 1;
        }
        Sig::store_next(q.cont_last, Some(node));
        q.cont_last = Sig::next_field(node);
    }

    /// Restore delayed non-message signals at the front of the middle queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:394 (restore_delayed_nm_signals),
    // OTP-29.1.1.
    pub fn restore_delayed_nm_signals(&mut self, saved: &mut SavedNMSignals<T>) -> bool {
        let Some(first) = saved.first.take() else {
            return false;
        };
        let last = saved.last.take();
        let lsig = match last {
            None => first,
            Some(node) => {
                Sig::load_next(Sig::next_field(node)).expect("the delayed chain has a tail")
            }
        };
        let q = self.q_mut();
        let cont_field: InqField = InqField::head(&mut q.cont);
        let last_next = Sig::next_field(lsig);
        Sig::store_next(last_next, q.cont);
        let next = if q.nmsigs_next == cont_field {
            last_next
        } else {
            q.nmsigs_next
        };
        Sig::set_specific(lsig, next);
        if q.nmsigs_last.is_null() {
            q.nmsigs_last = match last {
                None => cont_field,
                Some(node) => Sig::next_field(node),
            };
        } else if q.nmsigs_last == cont_field {
            q.nmsigs_last = last_next;
        }
        if q.cont.is_none() {
            q.cont_last = last_next;
        }
        q.cont = Some(first);
        q.nmsigs_next = cont_field;
        true
    }

    /// Unlink the first node (remove_middleq_sig at `&cont`; for the first non-message signal
    /// remove_nm_sig); an emptied queue gets `cont_last = &cont` back. A message taken out
    /// leaves the offset of the non-message signal after it (or the trailing messages).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3745-3772 (remove_middleq_sig,
    // remove_nm_sig), OTP-29.1.1.
    #[inline]
    fn pop_front_node(&mut self) -> Option<NodePtr> {
        let q = self.q_mut();
        let sig = q.cont?;
        let cont_field: InqField = InqField::head(&mut q.cont);
        let sig_next = Sig::next_field(sig);
        if arinsal_term::message::sigtag::is_signal(Sig::tag(sig)) {
            if raw::handled_marker(sig) {
                debug_assert_ne!(q.nmsigs_next, cont_field);
            } else {
                debug_assert_eq!(q.nmsigs_next, cont_field);
                debug_assert_eq!(Sig::mlenoffs(sig), 0);
                q.nmsigs_next = Sig::specific(sig);
            }
        } else if q.nmsigs_next.is_null() {
            q.mlenoffs -= 1;
        } else {
            let nmsig = raw::deref_field(q.nmsigs_next).expect("nmsigs.next names a signal");
            Sig::set_mlenoffs(nmsig, Sig::mlenoffs(nmsig) - 1);
        }
        if q.cont_last == sig_next {
            q.cont_last = cont_field;
        }
        if q.nmsigs_next == sig_next {
            q.nmsigs_next = cont_field;
        }
        if q.nmsigs_last == sig_next {
            q.nmsigs_last = cont_field;
        }
        if q.nmsigs_next.is_null() {
            // The last non-message signal is gone (erts clears `nmsigs.last` when handling
            // stops with no next non-message signal).
            q.nmsigs_last = InqField::NULL;
        }
        q.cont = Sig::take_next(sig);
        Some(sig)
    }

    /// Take the first signal out.
    #[inline]
    pub fn pop_front_signal(&mut self) -> Option<OwnedSignal<T>> {
        self.pop_front_node().map(raw::owned_signal)
    }

    /// Splice the whole of `other` onto the end, leaving it empty, with its non-message chain
    /// and message offsets. Returns whether the fetch needs to set `ERTS_PSFLG_SIG_Q`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:1366-1433 (erts_proc_sig_fetch__: the
    // middle-queue branches), OTP-29.1.1.
    #[inline]
    pub fn append(&mut self, other: &mut ErtsSignalInQueue) -> bool {
        let Some(first) = other.first_node() else {
            return false;
        };
        let q = self.q_mut();
        let set_sig_q = if other.nmsigs_next.is_null() {
            q.mlenoffs += other.mlenoffs;
            true
        } else {
            let nmsig = Sig::load_next(other.nmsigs_next).expect("nmsigs.next names a signal");
            Sig::set_mlenoffs(nmsig, Sig::mlenoffs(nmsig) + q.mlenoffs);
            q.mlenoffs = other.mlenoffs;
            let next = other.relink_head(other.nmsigs_next, q.cont_last);
            let set_sig_q = q.nmsigs_last.is_null();
            if set_sig_q {
                debug_assert!(q.nmsigs_next.is_null());
                q.nmsigs_next = next;
            } else {
                let sig = raw::deref_field(q.nmsigs_last).expect("nmsigs.last names a signal");
                debug_assert!(Sig::specific(sig).is_null());
                Sig::set_specific(sig, next);
            }
            q.nmsigs_last = other.relink_head(other.nmsigs_last, q.cont_last);
            set_sig_q
        };
        Sig::store_next(q.cont_last, Some(first));
        q.cont_last = other.last;
        other.reset();
        set_sig_q
    }

    /// Free every signal, receive markers excepted (they belong to their block), and leave the
    /// queue empty and anchored.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_cleanup_queues), OTP-29.1.1.
    pub fn clear(&mut self) {
        let q = self.q_mut();
        let mut node = q.cont.take();
        q.cont_last = InqField::head(&mut q.cont);
        q.nmsigs_next = InqField::NULL;
        q.nmsigs_last = InqField::NULL;
        q.mlenoffs = 0;
        while let Some(current) = node {
            node = Sig::take_next(current);
            if !RecvMarker::is_marker_node(current) {
                drop(raw::owned_signal::<T>(current));
            }
        }
    }

    /// The non-message chain from `sig_qs.nmsigs.next` through `specific.next`, and whether
    /// `nmsigs.last` names its last signal.
    #[cfg(test)]
    pub(crate) fn nm_chain(&self) -> (Vec<NodePtr>, bool) {
        let q = self.q();
        let (mut out, mut field, mut last) = (Vec::new(), q.nmsigs_next, InqField::NULL);
        while !field.is_null() {
            let node = raw::deref_field(field).expect("a chained field names a signal");
            out.push(node);
            last = field;
            field = Sig::specific(node);
        }
        (out, last == q.nmsigs_last)
    }

    /// `sig_qs.mlenoffs`.
    #[cfg(test)]
    pub(crate) fn mlenoffs(&self) -> isize {
        self.q().mlenoffs
    }

    /// The nodes first to last (`ErtsMessage *`), for a walk that switches on each node's
    /// tag (`ERTS_SIG_IS_MSG`); a node is not unlinked while the walk lends it.
    pub fn nodes(&self) -> impl Iterator<Item = NonNull<SignalNode<T>>> + use<'a, T> {
        let mut next = self.q().cont;
        std::iter::from_fn(move || {
            let node = next?;
            next = Sig::load_next(Sig::next_field(node));
            Some(raw::typed(node))
        })
    }
}
