//! Port of `erts/emulator/beam/erl_proc_sig_queue.c`, OTP-29.1.1.
//! Selective receive state owned by the running process: the receive marker block and the
//! save pointer operations of the message queue.

use crate::Process;
use crate::proc_create::raw::ErtsPSD;
use crate::process::{MessageNode, MessageNodePtr, MessageQueue, SaveField};
use crate::{
    Event, RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END, RECV_MARKER_TYPE_RECV,
    RECV_MARKER_TYPE_YIELD, RecvMarker,
};
use arinsal_term::ErtsSignalPrivQueues;
use arinsal_term::message::InqField;
use arinsal_term::pflags::{F_INSLPQUEUE, F_TIMO};
use arinsal_term::{Term, TermBuilder};
use std::sync::atomic::AtomicPtr;

pub(crate) mod raw;

pub(crate) use arinsal_term::erl_proc_sig_queue::ErtsRecvMarkerBlock;
use arinsal_term::erl_proc_sig_queue::{
    ERTS_RECV_MARKER_BLOCK_SIZE as MARKER_SLOTS, ERTS_RECV_MARKER_PASS_MAX as MARKER_PASS_MAX,
};

type Marker = RecvMarker;

/// `sig_qs.flags` bits of the prio queue (erl_process.h:1675-1677).
pub(crate) const FS_PRIO_MQ_SAVE: u32 = 1 << 16;
pub(crate) const FS_PRIO_MQ_END_MARK: u32 = 1 << 18;
/// `FS_PRIO_MQ`: the prio queue is installed (priority items exist).
pub(crate) const FS_PRIO_MQ: u32 = 1 << 17;
/// `FS_HANDLING_SIGS`: the process's signals are being handled (erl_process.h:1663).
pub(crate) const FS_HANDLING_SIGS: u32 = 1 << 4;
/// `FS_WAIT_HANDLE_SIGS`: the process waits for a dirty signal handler to finish handling
/// its signals (erl_process.h:1664).
pub(crate) const FS_WAIT_HANDLE_SIGS: u32 = 1 << 5;
/// `FS_FLUSHING_SIGS`: currently flushing signals (erl_process.h:1666).
pub(crate) const FS_FLUSHING_SIGS: u32 = 1 << 7;
/// `FS_FLUSHED_SIGS`: flushing of signals completed (erl_process.h:1667).
pub(crate) const FS_FLUSHED_SIGS: u32 = 1 << 8;

/// A BIF of the process waits for its flush signal, which is not handled yet: until then no
/// other signals are fetched and no system tasks run.
///
/// Unlike erts, which goes on so until the BIF runs again and clears both flags. That never
/// happens when one of the flushed signals suspended the process: the signal that resumes it stays
/// in the outer queue, its system tasks stay queued, and a scheduler takes it up without end.
// Port of erts/emulator/beam/erl_process.c, erl_proc_sig_queue.c (`sig_qs.flags &
// FS_FLUSHING_SIGS`), OTP-29.1.1.
#[inline(always)]
pub(crate) const fn is_flushing_sigs(flags: u32) -> bool {
    flags & (FS_FLUSHING_SIGS | FS_FLUSHED_SIGS) == FS_FLUSHING_SIGS
}
/// `FS_NON_FETCH_CNT1`: one schedule-out of an active, monitored or receive-traced process
/// that did not fetch its outer signal queue (erl_process.h:1668).
pub(crate) const FS_NON_FETCH_CNT1: u32 = 1 << 9;
/// `FS_NON_FETCH_CNT_MASK`: the three-bit non-fetch counter (erl_process.h:1724).
pub(crate) const FS_NON_FETCH_CNT_MASK: u32 = 7 << 9;
/// `FS_MON_MSGQ_LEN_HIGH`: a system monitor session has a long_message_queue limit this
/// process has not reached (erl_process.h:1671).
pub(crate) const FS_MON_MSGQ_LEN_HIGH: u32 = 1 << 12;
/// `FS_MON_MSGQ_LEN_LOW`: this process reached the limit of some session and is on its way
/// down to that session's lower limit (erl_process.h:1672).
pub(crate) const FS_MON_MSGQ_LEN_LOW: u32 = 1 << 13;
/// The save info of `sig_qs.flags` (erl_process.h:1705-1710): how the save pointer was set.
const FS_SET_SAVE_INFO_MASK: u32 = 3 << 14;
const FS_SET_SAVE_INFO_FIRST: u32 = 0;
const FS_SET_SAVE_INFO_RCVM: u32 = 1 << 14;
const FS_SET_SAVE_INFO_MARK: u32 = 2 << 14;
const FS_SET_SAVE_INFO_LAST: u32 = 3 << 14;

const PRIO_Q_MARK_END: usize = 0;
const PRIO_Q_MARK_CONT: usize = 1;

/// `ErtsPrioItemType`: the kinds of priority items that keep the prio queue installed.
// Port of erts/emulator/beam/erl_proc_sig_queue.h:1838-1842 (ErtsPrioItemType), OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrioItemType {
    Alias,
    Link,
    Monitor,
}

/// `ErtsPrioQInfo`: the end marker of the prio queue, the marker where a receive continues
/// once it passed the prio queue, and the count of priority items (aliases, links, monitors)
/// that keep the prio queue installed.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:247-258 (ErtsPrioQInfo) and 9005
// (create_prio_q_info), OTP-29.1.1.
pub(crate) struct PrioQInfo {
    saved_save_info: u32,
    refc: isize,
    /// The per-type counts erts keeps under `DEBUG`.
    #[cfg(debug_assertions)]
    items: [isize; 3],
    marker: [Marker; 2],
}

impl PrioQInfo {
    fn new() -> Box<Self> {
        let mut pq = Box::new(Self {
            saved_save_info: 0,
            refc: 0,
            #[cfg(debug_assertions)]
            items: [0; 3],
            marker: Default::default(),
        });
        pq.marker[PRIO_Q_MARK_END].mark_type = RECV_MARKER_TYPE_PRIO_Q_END;
        pq.marker[PRIO_Q_MARK_CONT].mark_type = RECV_MARKER_TYPE_PRIO_Q_CONT;
        for marker in &mut pq.marker {
            marker.pass = 100;
            marker.next_ix = -100;
            marker.prev_ix = -100;
        }
        pq
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:9138-9297, OTP-29.1.1.
fn contains_reference(term: Term, reference: Term) -> bool {
    arinsal_term::term_contains(term, reference)
}

impl Process {
    pub(crate) fn recv_marker_block(&self) -> Option<&ErtsRecvMarkerBlock> {
        raw::recv_marker_block(&self.heap.abi.sig_qs.recv_mrk_blk)
    }
}

impl crate::CP<'_> {
    fn recv_marker_block_mut(&mut self) -> Option<&mut ErtsRecvMarkerBlock> {
        raw::recv_marker_block_mut(&mut self.heap_mut().abi.sig_qs.recv_mrk_blk)
    }
}

impl MessageQueue<'_> {
    fn save_info(&self) -> u32 {
        self.flags() & FS_SET_SAVE_INFO_MASK
    }

    fn set_save_info(&mut self, info: u32) {
        let flags = self.flags_mut();
        *flags = (*flags & !FS_SET_SAVE_INFO_MASK) | info;
    }

    /// Remove a queued priority marker and clear its queue state.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9065 (destroy_prio_q_info), OTP-29.1.1.
    fn remove_prio_q_marker(&mut self, psd: &mut AtomicPtr<ErtsPSD>, which: usize) {
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
        )
        .expect("prio queue info");
        self.remove_marker(&mut pq.marker[which]);
        pq.marker[which].in_msgq = 0;
        pq.marker[which].in_sigq = 0;
    }

    /// `destroy_prio_q_info`: the prio queue markers leave the message queue and the info is
    /// freed; outside process termination only once no priority item and no prio queue
    /// end marker is left.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9065 (destroy_prio_q_info), OTP-29.1.1.
    fn destroy_prio_q_info(&mut self, psd: &mut AtomicPtr<ErtsPSD>, terminating: bool) {
        debug_assert!(terminating || self.flags() & FS_PRIO_MQ_SAVE == 0);
        debug_assert!(terminating || self.flags() & FS_PRIO_MQ_END_MARK == 0);
        debug_assert!(
            terminating || {
                crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                    psd,
                    crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                )
                .is_some_and(|pq| pq.refc == 0)
            }
        );
        for which in [PRIO_Q_MARK_END, PRIO_Q_MARK_CONT] {
            let in_msgq = crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                psd,
                crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
            )
            .expect("prio queue info")
            .marker[which]
                .in_msgq
                != 0;
            if in_msgq {
                self.remove_prio_q_marker(psd, which);
            }
        }
        let pq = crate::proc_create::raw::erts_psd_set::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
            None,
        )
        .expect("prio queue info");
        drop(pq);
        if let Some(blk) = raw::recv_marker_block_mut(self.recv_mrk_blk_mut()) {
            for marker in &mut blk.marker {
                marker.in_prioq = 0;
            }
        }
    }

    /// Pass the markers starting at `field`: a receive marker passed more than
    /// `ERTS_RECV_MARKER_PASS_MAX` times (or any, when `leading`) is dequeued; the end of
    /// the prio queue sends the save pointer where the receive continues.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4431 (msgq_pass_recv_markers) and
    // 4046 (recv_marker_dequeue), OTP-29.1.1.
    fn msgq_pass_recv_markers(
        &mut self,
        psd: &mut AtomicPtr<ErtsPSD>,
        mut field: SaveField,
        leading: bool,
    ) -> SaveField {
        while let Some(marker) = self.marker_at(field) {
            match marker.mark_type {
                RECV_MARKER_TYPE_RECV => {
                    let addr = std::ptr::from_ref(marker) as usize;
                    let mut blkp = *self.recv_mrk_blk_mut();
                    let b = raw::recv_marker_block_mut(&mut blkp)
                        .expect("a queued marker has its block");
                    let ix = b.ix_of(addr);
                    let marker = &mut b.marker[ix];
                    let dequeue = leading || {
                        marker.pass += 1;
                        marker.pass > MARKER_PASS_MAX
                    };
                    if !dequeue {
                        field = marker.next_field();
                        continue;
                    }
                    debug_assert!(marker.in_sigq > 0 && marker.in_msgq != 0);
                    self.remove_marker(marker);
                    marker.in_prioq = 0;
                    marker.in_msgq = 0;
                    marker.in_sigq = 0;
                    if b.deallocate(ix) {
                        raw::recv_marker_free_block(self.recv_mrk_blk_mut());
                    }
                }
                RECV_MARKER_TYPE_YIELD => {
                    field = self.next_of(field).expect("yield marker");
                }
                RECV_MARKER_TYPE_PRIO_Q_END => {
                    if leading && self.save_info() == FS_SET_SAVE_INFO_FIRST {
                        // Empty prio queue; remove the end marker. The info stays while
                        // priority items keep the prio queue installed.
                        *self.flags_mut() &= !(FS_PRIO_MQ_SAVE | FS_PRIO_MQ_END_MARK);
                        if self.flags() & FS_PRIO_MQ != 0 {
                            self.remove_prio_q_marker(psd, PRIO_Q_MARK_END);
                        } else {
                            self.destroy_prio_q_info(psd, false);
                        }
                    } else {
                        *self.flags_mut() &= !FS_PRIO_MQ_SAVE;
                        if self.save_info() != FS_SET_SAVE_INFO_FIRST {
                            return self.msgq_pass_recv_markers_prioq_end(psd);
                        }
                        field = self.next_of(field).expect("prio end marker");
                    }
                }
                RECV_MARKER_TYPE_PRIO_Q_CONT => {
                    self.remove_prio_q_marker(psd, PRIO_Q_MARK_CONT);
                }
                kind => unreachable!("invalid receive marker type {kind}"),
            }
        }
        field
    }

    /// The end of the prio queue was reached: continue where the save pointer was before
    /// the prio queue got its messages.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4484 (msgq_pass_recv_markers_prioq_end),
    // OTP-29.1.1.
    fn msgq_pass_recv_markers_prioq_end(&mut self, psd: &mut AtomicPtr<ErtsPSD>) -> SaveField {
        let field = match self.save_info() {
            FS_SET_SAVE_INFO_MARK => {
                let (saved, field) = crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                    psd,
                    crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                )
                .map(|pq| (pq.saved_save_info, pq.marker[PRIO_Q_MARK_CONT].prev_next()))
                .expect("prio queue info");
                self.remove_prio_q_marker(psd, PRIO_Q_MARK_CONT);
                self.set_save_info(saved);
                field
            }
            FS_SET_SAVE_INFO_RCVM => {
                let mut blkp = *self.recv_mrk_blk_mut();
                let blk = raw::recv_marker_block_mut(&mut blkp).expect("a receive marker block");
                let ix = blk.set_save_ix as usize;
                if blk.marker[ix].in_msgq != 0 {
                    blk.marker[ix].next_field()
                } else {
                    self.recv_marker_pending_set_save(blk, ix);
                    self.last_field()
                }
            }
            _ => unreachable!("invalid message queue state at the end of the prio queue"),
        };
        self.msgq_pass_recv_markers(psd, field, false)
    }

    /// Pass the markers at the save pointer, if any (`erts_msgq_pass_recv_markers`).
    #[inline(always)]
    pub(crate) fn pass_markers_at_save(&mut self, psd: &mut AtomicPtr<ErtsPSD>) {
        let save = self.save_field();
        if self.marker_at(save).is_some() {
            let field = self.msgq_pass_recv_markers(psd, save, false);
            self.pass_save_to(field);
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4591
    // (erts_msgq_remove_leading_recv_markers_set_save_first), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn remove_leading_recv_markers_set_save_first(&mut self, psd: &mut AtomicPtr<ErtsPSD>) {
        let flags = self.flags_mut();
        if *flags & FS_PRIO_MQ_END_MARK != 0 {
            *flags |= FS_PRIO_MQ_SAVE;
        } else {
            debug_assert_eq!(*flags & FS_PRIO_MQ_SAVE, 0);
        }
        self.set_save_info(FS_SET_SAVE_INFO_FIRST);
        let first = self.first_field();
        let field = self.msgq_pass_recv_markers(psd, first, true);
        self.pass_save_to(field);
    }

    /// Save past the priority queue until the marker reaches the inner queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2123
    // (erts_msgq_recv_marker_pending_set_save__), OTP-29.1.1.
    fn recv_marker_pending_set_save(&mut self, blk: &mut ErtsRecvMarkerBlock, ix: usize) {
        self.set_save_end();
        *self.flags_mut() &= !FS_PRIO_MQ_SAVE;
        blk.marker[ix].set_save = 1;
        debug_assert_eq!(blk.pending_set_save_ix, -1);
        blk.pending_set_save_ix = ix as i8;
    }
}

impl Process {
    /// Add a priority item while the caller owns the signal queue and PSD under MAIN.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_prio_item_added), OTP-29.1.1.
    pub(crate) fn prio_item_added_fields(
        qs: &mut ErtsSignalPrivQueues,
        psd: &mut AtomicPtr<ErtsPSD>,
        item: PrioItemType,
    ) {
        if qs.flags & FS_PRIO_MQ == 0 {
            qs.flags |= FS_PRIO_MQ;
            if qs.flags & FS_PRIO_MQ_END_MARK == 0 {
                let previous = crate::proc_create::raw::erts_psd_set::<PrioQInfo>(
                    psd,
                    crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                    Some(PrioQInfo::new()),
                );
                debug_assert!(previous.is_none());
            }
        }
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
        )
        .expect("prio queue info");
        pq.refc += 1;
        #[cfg(debug_assertions)]
        {
            pq.items[item as usize] += 1;
            debug_assert_eq!(pq.refc, pq.items.iter().sum::<isize>());
        }
        let _ = item;
    }

    /// `erts_proc_sig_prio_item_deleted`: a priority alias, link or monitor is gone; the last
    /// one uninstalls the prio queue. Its info is destroyed at once when the prio queue is
    /// empty, otherwise when a receive reaches the end marker of the empty prio queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9502 (erts_proc_sig_prio_item_deleted),
    // OTP-29.1.1.
    pub(crate) fn prio_item_deleted(
        qs: &mut ErtsSignalPrivQueues,
        psd: &mut AtomicPtr<ErtsPSD>,
        item: PrioItemType,
    ) {
        debug_assert!(qs.flags & FS_PRIO_MQ != 0);
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
        )
        .expect("prio queue info");
        pq.refc -= 1;
        #[cfg(debug_assertions)]
        {
            pq.items[item as usize] -= 1;
            debug_assert!(pq.refc >= 0 && pq.items.iter().all(|n| *n >= 0));
            debug_assert_eq!(pq.refc, pq.items.iter().sum::<isize>());
        }
        let _ = item;
        if pq.refc == 0 {
            qs.flags &= !FS_PRIO_MQ;
            if qs.flags & FS_PRIO_MQ_END_MARK == 0 {
                MessageQueue::new(qs).destroy_prio_q_info(psd, false);
            }
        }
    }

    /// The prio queue info of a terminating process goes away first
    /// (`erts_proc_sig_handle_exit`); priority items deleted while exiting do not count down.
    /// The flags go with it: with a long signal queue the exit yields and comes here again. erts
    /// leaves them set and crashes then on the info it has freed.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7270-7271 (erts_proc_sig_handle_exit),
    // OTP-29.1.1.
    pub(crate) fn destroy_prio_q_info_terminating(
        qs: &mut ErtsSignalPrivQueues,
        psd: &mut AtomicPtr<ErtsPSD>,
    ) {
        if qs.flags & (FS_PRIO_MQ | FS_PRIO_MQ_END_MARK) != 0 {
            MessageQueue::new(qs).destroy_prio_q_info(psd, true);
            qs.flags &= !(FS_PRIO_MQ | FS_PRIO_MQ_SAVE | FS_PRIO_MQ_END_MARK);
        }
    }

    /// Whether the middle signal queue is empty (`!c_p->sig_qs.cont`).
    pub(crate) fn sig_cont_empty(&self) -> bool {
        self.sig_cont().is_empty()
    }

    /// Release a receive marker unlinked from the middle queue during process exit.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7449 (erts_proc_sig_handle_exit:
    // ERTS_SIG_Q_OP_RECV_MARK), OTP-29.1.1.
    pub(crate) fn recv_marker_exit(
        slot: &mut *mut ErtsRecvMarkerBlock,
        node: crate::OwnedSignal<Event>,
    ) {
        let addr = RecvMarker::from_signal(node);
        let b = raw::recv_marker_block_mut(slot).expect("a queued marker has its block");
        let ix = b.ix_of(addr);
        let marker = &mut b.marker[ix];
        debug_assert_eq!(marker.mark_type, RECV_MARKER_TYPE_RECV);
        marker.in_msgq = 0;
        marker.in_sigq = 0;
        marker.set_save = 0;
        if b.deallocate(ix) {
            raw::recv_marker_free_block(slot);
        }
    }

    /// `ERTS_SIG_Q_OP_RECV_MARK`: update the marker in place and the save field if requested.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6893-6945, OTP-29.1.1.
    pub(crate) fn handle_recv_marker(
        msgq: &mut MessageQueue<'_>,
        at: SaveField,
        signal: MessageNodePtr,
    ) -> bool {
        let marker = msgq.marker_at(at).expect("queued receive marker");
        let addr = std::ptr::from_ref(marker) as usize;
        let mut blkp = *msgq.recv_mrk_blk_mut();
        let b = raw::recv_marker_block_mut(&mut blkp).expect("a queued marker has its block");
        let ix = b.ix_of(addr);
        let marker = &mut b.marker[ix];
        let set_save = marker.set_save != 0;
        if marker.in_sigq < 0 {
            if set_save {
                msgq.set_save_field(at);
            }
            let node = msgq.middle_queue().remove_nm_sig(signal, None);
            RecvMarker::from_signal(node);
            marker.in_prioq = 0;
            marker.in_msgq = 0;
            marker.in_sigq = 0;
            marker.set_save = 0;
            if b.deallocate(ix) {
                raw::recv_marker_free_block(msgq.recv_mrk_blk_mut());
            }
        } else {
            msgq.middle_queue().handle_recv_marker(signal, marker);
            if set_save {
                marker.set_save = 0;
                msgq.set_save_field(marker.next_field());
            }
        }
        if set_save {
            if let Some(b) = raw::recv_marker_block_mut(msgq.recv_mrk_blk_mut()) {
                b.pending_set_save_ix = -1;
            }
            *msgq.flags_mut() &= !FS_PRIO_MQ_SAVE;
        }
        set_save
    }
}

impl crate::CP<'_> {
    /// `erts_msgq_set_save_first`: leave the receive; leading markers are passed (receive
    /// markers removed, an empty prio queue's end marker too).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2331 (erts_msgq_set_save_first) and
    // erl_proc_sig_queue.c:4591 (erts_msgq_remove_leading_recv_markers_set_save_first),
    // OTP-29.1.1.
    #[inline]
    pub(crate) fn msgq_set_save_first(&mut self) {
        if let Some(blk) = self.recv_marker_block_mut() {
            blk.clear_pending_set_save();
        }
        if raw::first_is_receive_marker(self.process()) {
            let (heap, _, psd) = self.rootset_mut();
            MessageQueue::new(&mut heap.abi.sig_qs).remove_leading_recv_markers_set_save_first(psd);
        } else {
            let qs = &mut self.heap_mut().abi.sig_qs;
            if qs.flags & FS_PRIO_MQ_END_MARK != 0 {
                qs.flags |= FS_PRIO_MQ_SAVE;
            } else {
                debug_assert_eq!(qs.flags & FS_PRIO_MQ_SAVE, 0);
            }
            qs.flags &= !FS_SET_SAVE_INFO_MASK;
            qs.save = InqField::head(&mut qs.first);
        }
    }

    /// `erts_msgq_set_save_end`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2397, OTP-29.1.1 (the caller fetched).
    pub(crate) fn msgq_set_save_end(&mut self) {
        if self.process().sig_cont_empty() {
            self.msgq().set_save_end();
            self.heap_mut().abi.sig_qs.flags &= !FS_PRIO_MQ_SAVE;
        } else {
            self.recv_marker_create_insert_set_save();
        }
        self.msgq().set_save_info(FS_SET_SAVE_INFO_LAST);
    }

    /// Link a priority message at the end of the prio queue; a save pointer outside the prio
    /// queue moves before it, a marker remembering where to continue. Return the field
    /// that names the inserted message under MAIN.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9300
    // (insert_prepared_prio_msg_attached), OTP-29.1.1.
    pub(crate) fn insert_prio_message(&mut self, node: MessageNode) -> (SaveField, Term, i32) {
        let message = node.message_words().term;
        let mut cnt = 1;
        let empty_prio_q = self.heap_mut().abi.sig_qs.flags & FS_PRIO_MQ_END_MARK == 0;
        let mut blkp = self.heap_mut().abi.sig_qs.recv_mrk_blk;
        let slot = &mut blkp;
        if let Some(blk) = raw::recv_marker_block_mut(slot) {
            // References of receive markers seen in this prio message (`in_prioq`).
            for ix in 0..MARKER_SLOTS {
                if empty_prio_q {
                    blk.marker[ix].in_prioq = 0;
                }
                if crate::signals::ref_id(blk.refs[ix]).is_some()
                    && blk.marker[ix].in_sigq != 0
                    && blk.marker[ix].in_prioq == 0
                    && contains_reference(message, blk.refs[ix])
                {
                    blk.marker[ix].in_prioq = 1;
                    cnt += 4;
                }
            }
        }
        debug_assert!(self.heap_mut().abi.sig_qs.flags & FS_PRIO_MQ != 0);
        let (heap, _, psd) = self.rootset_mut();
        let mut msgq = MessageQueue::new(&mut heap.abi.sig_qs);
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
        )
        .expect("a priority message needs an installed prio queue");
        if *msgq.flags_mut() & FS_PRIO_MQ_SAVE == 0 {
            let save_info = *msgq.flags_mut() & FS_SET_SAVE_INFO_MASK;
            let set_save = match save_info {
                FS_SET_SAVE_INFO_FIRST => true,
                FS_SET_SAVE_INFO_LAST => false,
                FS_SET_SAVE_INFO_RCVM => raw::recv_marker_block(slot)
                    .is_some_and(|blk| blk.marker[blk.set_save_ix as usize].in_prioq != 0),
                _ => unreachable!("save mark set while save is outside the prio queue"),
            };
            if empty_prio_q {
                let first = msgq.first_field();
                msgq.insert_marker_at(first, &mut pq.marker[PRIO_Q_MARK_END]);
                *msgq.flags_mut() |= FS_PRIO_MQ_END_MARK;
            }
            if set_save {
                if pq.marker[PRIO_Q_MARK_CONT].in_msgq != 0 {
                    msgq.remove_marker(&mut pq.marker[PRIO_Q_MARK_CONT]);
                    pq.marker[PRIO_Q_MARK_CONT].in_msgq = 0;
                    pq.marker[PRIO_Q_MARK_CONT].in_sigq = 0;
                }
                let save = msgq.save_field();
                msgq.insert_marker_at(save, &mut pq.marker[PRIO_Q_MARK_CONT]);
                pq.saved_save_info = save_info;
                let flags = msgq.flags_mut();
                *flags = (*flags & !FS_SET_SAVE_INFO_MASK) | FS_SET_SAVE_INFO_MARK;
                let end = pq.marker[PRIO_Q_MARK_END].prev_next();
                msgq.set_save_field(end);
                *msgq.flags_mut() |= FS_PRIO_MQ_SAVE;
            }
        }
        let field = pq.marker[PRIO_Q_MARK_END].prev_next();
        msgq.insert_before_marker(&mut pq.marker[PRIO_Q_MARK_END], node);
        (field, message, cnt)
    }

    /// `erts_proc_sig_prio_item_added`: a priority alias, link or monitor was created; the
    /// first one installs the prio queue (its info is created unless a prio queue end marker
    /// still holds it).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9543 (erts_proc_sig_prio_item_added),
    // OTP-29.1.1.
    pub(crate) fn prio_item_added(&mut self, item: PrioItemType) {
        let (heap, _, psd) = self.rootset_mut();
        Process::prio_item_added_fields(&mut heap.abi.sig_qs, psd, item);
    }

    /// `erts_proc_sig_prio_item_deleted(c_p, type)`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_prio_item_deleted),
    // OTP-29.1.1.
    #[inline]
    pub(crate) fn prio_item_deleted(&mut self, item: PrioItemType) {
        let (heap, _, psd) = self.rootset_mut();
        Process::prio_item_deleted(&mut heap.abi.sig_qs, psd, item);
    }

    /// Allocate a marker for `uniq`: a free one, or the least recently allocated (preferably
    /// unused) one that is in the message queue. `None` when every marker waits in the
    /// middle queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4148 (recv_marker_reuse) and 4243
    // (recv_marker_alloc), OTP-29.1.1.
    fn recv_marker_alloc(&mut self) -> Option<usize> {
        let mut blkp = self.heap_mut().abi.sig_qs.recv_mrk_blk;
        let Some(b) = raw::recv_marker_block_mut(&mut blkp) else {
            raw::recv_marker_alloc_block(&mut self.heap_mut().abi.sig_qs.recv_mrk_blk);
            return Some(0);
        };
        let ix = if b.free_ix >= 0 {
            let ix = b.free_ix as usize;
            let used_ix = b.used_ix;
            b.free_ix = b.marker[ix].next_ix;
            let pix = b.marker[used_ix as usize].prev_ix;
            b.marker[ix].prev_ix = pix;
            b.marker[ix].next_ix = used_ix;
            b.marker[pix as usize].next_ix = ix as i8;
            b.marker[used_ix as usize].prev_ix = ix as i8;
            ix
        } else {
            let used_ix = b.used_ix as usize;
            if b.marker[used_ix].in_msgq == 0 {
                return None;
            }
            let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
            let ix = if b.unused == 0 || b.refs[used_ix] == undefined {
                if b.refs[used_ix] == undefined {
                    b.unused -= 1;
                }
                b.used_ix = b.marker[used_ix].next_ix;
                used_ix
            } else {
                let mut ix = b.marker[used_ix].next_ix as usize;
                let found = loop {
                    if b.marker[ix].in_msgq == 0 {
                        break None;
                    }
                    if b.refs[ix] == undefined {
                        b.unused -= 1;
                        break Some(ix);
                    }
                    ix = b.marker[ix].next_ix as usize;
                };
                match found {
                    None => {
                        b.used_ix = b.marker[used_ix].next_ix;
                        used_ix
                    }
                    Some(ix) => {
                        // Move it to be the most recently allocated marker.
                        let pix = b.marker[ix].prev_ix;
                        let nix = b.marker[ix].next_ix;
                        b.marker[pix as usize].next_ix = nix;
                        b.marker[nix as usize].prev_ix = pix;
                        let pix = b.marker[used_ix].prev_ix;
                        b.marker[used_ix].prev_ix = ix as i8;
                        b.marker[pix as usize].next_ix = ix as i8;
                        b.marker[ix].next_ix = used_ix as i8;
                        b.marker[ix].prev_ix = pix;
                        ix
                    }
                }
            };
            debug_assert!(b.marker[ix].in_sigq != 0 && b.marker[ix].set_save == 0);
            self.msgq().remove_marker(&mut b.marker[ix]);
            let marker = &mut b.marker[ix];
            marker.in_prioq = 0;
            marker.in_msgq = 0;
            marker.in_sigq = 0;
            ix
        };
        Some(ix)
    }

    /// Link marker `ix` at the end of the message queue, or of the middle queue when signals
    /// wait there.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4290 (recv_marker_insert), OTP-29.1.1.
    fn recv_marker_insert(&mut self, ix: usize, setting: bool) {
        let cont = !self.process().sig_cont().is_empty();
        let mut blkp = self.heap_mut().abi.sig_qs.recv_mrk_blk;
        let blk = raw::recv_marker_block_mut(&mut blkp).expect("allocated marker block");
        let marker = &mut blk.marker[ix];
        marker.mark_type = RECV_MARKER_TYPE_RECV;
        marker.pass = 0;
        marker.set_save = 0;
        marker.in_sigq = 1;
        marker.in_prioq = 0;
        if !cont {
            marker.in_msgq = 1;
            let mut msgq = self.msgq();
            msgq.push_back_marker(marker.signal());
            if !setting && msgq.save_field() == marker.prev_next() {
                // A marker that just entered the message queue through the middle queue.
                marker.pass += 1;
                let last = msgq.last_field();
                msgq.pass_save_to(last);
            }
        } else {
            marker.in_msgq = 0;
            let signal = marker.signal();
            self.sig_cont_mut().push_back_marker(signal);
        }
    }

    /// Insert a receive marker after everything fetched so far, or `undefined` when both the
    /// message queue and the middle signal queue are empty or no marker can be had. The
    /// caller fetched the outer queue first.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2226 (erts_msgq_recv_marker_insert)
    // and erl_proc_sig_queue.c:4366 (erts_msgq_recv_marker_create_insert), OTP-29.1.1.
    pub(crate) fn reserve_receive_marker(&mut self) -> Term {
        let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
        if self.process().sig_cont().is_empty() && self.msgq().is_empty() {
            return undefined;
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:4084 (recv_marker_uniq), OTP-29.1.1.
        let id = arinsal_term::MIN_SMALL.wrapping_add(self.heap_mut().abi.uniq);
        let Some(ix) = self.recv_marker_alloc() else {
            return undefined;
        };
        let id_term = TermBuilder::new(self.heap_mut()).int_from_i64(id);
        self.heap_mut().abi.uniq = self.heap_mut().abi.uniq.wrapping_add(1);
        self.recv_marker_block_mut().expect("allocated").refs[ix] = id_term;
        self.recv_marker_insert(ix, false);
        id_term
    }

    /// Insert a marker into the middle queue that sets the save pointer when it enters the
    /// message queue and is removed there.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4380
    // (erts_msgq_recv_marker_create_insert_set_save), OTP-29.1.1.
    pub(crate) fn recv_marker_create_insert_set_save(&mut self) {
        let Some(ix) = self.recv_marker_alloc() else {
            return;
        };
        self.recv_marker_block_mut().expect("allocated").refs[ix] = Term::NIL;
        self.recv_marker_insert(ix, true);
        self.recv_marker_set_save(ix);
        let b = self.recv_marker_block_mut().expect("allocated");
        debug_assert!(b.marker[ix].in_msgq == 0 && b.marker[ix].set_save != 0);
        b.marker[ix].in_sigq = -1;
    }

    /// `erts_msgq_recv_marker_bind`: a non-reference leaves the marker unused.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2238, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn bind_receive_marker(&mut self, marker: Term, reference: Term) {
        if (marker.as_small().is_some() || marker.is_big())
            && let Some(blk) = self.recv_marker_block_mut()
            && let Some(ix) = blk.find(marker)
        {
            match reference.is_internal_ref() {
                true => blk.refs[ix] = reference,
                false => {
                    blk.unused += 1;
                    blk.refs[ix] = Term::atom(arinsal_term::atoms::UNDEFINED);
                    blk.marker[ix].pass = MARKER_PASS_MAX;
                }
            }
        }
    }

    /// `erts_msgq_recv_marker_clear`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2203, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn clear_receive_marker(&mut self, term: Term) {
        if term.as_small().is_none() && !term.is_big() && !term.is_internal_ref() {
            return;
        }
        if let Some(blk) = self.recv_marker_block_mut()
            && let Some(ix) = blk.find(term)
        {
            blk.unused += 1;
            blk.refs[ix] = Term::atom(arinsal_term::atoms::UNDEFINED);
            blk.marker[ix].pass = MARKER_PASS_MAX;
        }
    }

    /// `erts_msgq_recv_marker_set_save__`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2151, OTP-29.1.1.
    fn recv_marker_set_save(&mut self, ix: usize) {
        let mut blkp = self.heap_mut().abi.sig_qs.recv_mrk_blk;
        let blk = raw::recv_marker_block_mut(&mut blkp).expect("a receive marker block");
        blk.clear_pending_set_save();
        debug_assert!(blk.marker[ix].set_save == 0 && blk.marker[ix].in_sigq != 0);
        let (heap, _, psd) = self.rootset_mut();
        let mut msgq = MessageQueue::new(&mut heap.abi.sig_qs);
        if blk.marker[ix].in_msgq == 0 {
            msgq.recv_marker_pending_set_save(blk, ix);
        } else {
            let field = if blk.marker[ix].in_prioq != 0 && msgq.flags() & FS_PRIO_MQ_END_MARK != 0 {
                // Messages with the reference were seen in the prio queue: scan it first.
                *msgq.flags_mut() |= FS_PRIO_MQ_SAVE;
                msgq.first_field()
            } else {
                // The prio queue is empty or has no message with the reference.
                blk.marker[ix].in_prioq = 0;
                *msgq.flags_mut() &= !FS_PRIO_MQ_SAVE;
                blk.marker[ix].next_field()
            };
            let field = if msgq.marker_at(field).is_some() {
                msgq.msgq_pass_recv_markers(psd, field, false)
            } else {
                field
            };
            msgq.set_save_field(field);
        }
        msgq.set_save_info(FS_SET_SAVE_INFO_RCVM);
        if let Some(blk) = self.recv_marker_block_mut() {
            blk.set_save_ix = ix as i8;
        }
    }

    /// `erts_msgq_recv_marker_set_save`: move the save pointer past the marker of
    /// `reference`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2281, OTP-29.1.1.
    pub(crate) fn use_receive_marker(&mut self, term: Term) {
        if !term.is_internal_ref() {
            return;
        }
        if let Some(ix) = self
            .process()
            .recv_marker_block()
            .and_then(|blk| blk.find(term))
        {
            self.recv_marker_set_save(ix);
        }
    }

    pub(crate) fn loop_rec_end(&mut self) {
        // Port of erts/emulator/beam/erl_proc_sig_queue.h:2384 (erts_msgq_set_save_next),
        // OTP-29.1.1.
        let mut msgq = MessageQueue::new(&mut self.heap_mut().abi.sig_qs);
        msgq.set_save_next();
        if msgq.marker_at(msgq.save_field()).is_some() {
            self.pass_recv_markers();
        }
    }

    /// `erts_msgq_pass_recv_markers` at the save pointer. Out of line and given the process, so
    /// that the step past a message, of which a receive takes one for each message it leaves in
    /// the queue, needs no frame.
    #[cold]
    #[inline(never)]
    fn pass_recv_markers(&mut self) {
        let (heap, _, psd) = self.rootset_mut();
        MessageQueue::new(&mut heap.abi.sig_qs).pass_markers_at_save(psd);
    }

    #[inline(always)]
    pub(crate) fn timeout(&mut self) {
        // `timeout` leaves the current receive and prepares the next one.
        // Port of erts/emulator/beam/emu/msg_instrs.tab (`timeout`) and
        // erl_proc_sig_queue.h:2331 (`erts_msgq_set_save_first`), OTP-29.1.1.
        self.heap_mut().abi.flags &= !F_TIMO;
        self.msgq_set_save_first();
    }

    /// `CANCEL_TIMER(c_p)` when a receive takes a message: leaves the receive (F_INSLPQUEUE /
    /// F_TIMO cleared). Beyond erts: the receive timer is parked for the next receive
    /// (`erts_park_proc_timer`) instead of canceled.
    // Port of erts/emulator/beam/erl_process.h:1841-1849 (CANCEL_TIMER), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn park_receive_timer(&mut self) {
        let flags = self.heap_mut().abi.flags;
        if flags.intersects(F_INSLPQUEUE | F_TIMO) {
            if flags.intersects(F_INSLPQUEUE) {
                self.erts_park_proc_timer();
            } else {
                self.heap_mut().abi.flags &= !F_TIMO;
            }
        }
    }

    /// `CANCEL_TIMER(c_p)`: leaves the receive (F_INSLPQUEUE / F_TIMO cleared) and cancels a
    /// receive timer the scheduler set for it.
    // Port of erts/emulator/beam/erl_process.h:1841-1849 (CANCEL_TIMER) and
    // erl_hl_timer.c:2832-2846 (erts_cancel_proc_timer), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn cancel_receive_timer(&mut self) {
        let flags = self.heap_mut().abi.flags;
        if flags.intersects(F_INSLPQUEUE | F_TIMO) {
            if flags.intersects(F_INSLPQUEUE) {
                self.erts_cancel_proc_timer();
            } else {
                self.heap_mut().abi.flags &= !F_TIMO;
            }
        }
    }
}

/// Reserves a receive marker (`recv_marker_reserve`).
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2226 (erts_msgq_recv_marker_insert),
// OTP-29.1.1: the outer queue is fetched (`erts_proc_sig_fetch`) before the marker is
// inserted, with the scheduler data the process reaches through `c_p`.
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_insert(
    header: *mut arinsal_beamasm::ProcessHeader,
) -> Term {
    let p = &mut crate::CP::bif_p(header);
    crate::proc_create::raw::fetch_signals(p);
    p.reserve_receive_marker()
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerInsertFn =
    erts_msgq_recv_marker_insert;

/// Binds a receive marker to a reference (`recv_marker_bind`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_bind(
    header: *mut arinsal_beamasm::ProcessHeader,
    marker: Term,
    reference: Term,
) {
    let p = &mut crate::CP::bif_p(header);
    p.bind_receive_marker(marker, reference);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerBindFn =
    erts_msgq_recv_marker_bind;

/// Clears the marker of a reference (`recv_marker_clear`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_clear(
    header: *mut arinsal_beamasm::ProcessHeader,
    reference: Term,
) {
    let p = &mut crate::CP::bif_p(header);
    p.clear_receive_marker(reference);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerClearFn =
    erts_msgq_recv_marker_clear;

/// Moves the save pointer to the marker of a reference (`recv_marker_use`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_set_save(
    header: *mut arinsal_beamasm::ProcessHeader,
    reference: Term,
) {
    let p = &mut crate::CP::bif_p(header);
    p.use_receive_marker(reference);
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerSetSaveFn =
    erts_msgq_recv_marker_set_save;

/// `erts_proc_sig_receive_helper`, called by `i_loop_rec_shared` when the message queue is
/// exhausted at the save pointer: fetch the outer queue and handle signals until a message is
/// available, the queues are empty, or the reductions run out. The message node goes to
/// `*msgpp`, `get_out` to `*get_outp`; returns the reductions consumed.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7880 (erts_proc_sig_receive_helper)
// and erts/emulator/beam/jit/arm/instr_msg.cpp:108-181 (emit_i_loop_rec_shared), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_proc_sig_receive_helper(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    fcalls: i32,
    neg_o_reds: i32,
    msgpp: *mut u64,
    get_outp: *mut i32,
) -> i32 {
    let c_p = c_p.cast::<Process>();
    let result = Process::receive_helper(c_p, fcalls, neg_o_reds);
    let (consumed, message, get_out) = match result {
        (consumed, crate::process::ReceiveHelper::Message(node)) => {
            (consumed, node.as_ptr() as u64, 0)
        }
        (consumed, crate::process::ReceiveHelper::Wait) => (consumed, 0, 0),
        // erl_proc_sig_queue.c:7843 / :7864: `*get_outp` is 1 for an exiting process and -1
        // for a yield.
        (consumed, crate::process::ReceiveHelper::Yield) => (consumed, 0, -1),
        (consumed, crate::process::ReceiveHelper::Exiting) => (consumed, 0, 1),
    };
    crate::raw::jit_ffi::write_out(msgpp, message);
    crate::raw::jit_ffi::write_out(get_outp, get_out);
    consumed
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsProcSigReceiveHelperFn =
    erts_proc_sig_receive_helper;

/// Advances the save pointer (`loop_rec_end`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_set_save_next(header: *mut arinsal_beamasm::ProcessHeader) {
    let p = &mut crate::CP::bif_p(header);
    p.loop_rec_end();
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMsgqSetSaveNextFn =
    erts_msgq_set_save_next;

#[cfg(test)]
mod tests {
    use super::{MARKER_SLOTS, Process, Term};

    #[test]
    fn marker_block_is_allocated_only_for_a_nonempty_mailbox() {
        let mut process = crate::boot::test_empty_process();
        similar_asserts::assert_eq!(
            process.c_p().reserve_receive_marker(),
            Term::atom(arinsal_term::atoms::UNDEFINED)
        );
        assert!(process.heap.abi.sig_qs.recv_mrk_blk.is_null());
        process.msgq().push_back_term(Term::small(7).unwrap());
        let first = process.c_p().reserve_receive_marker();
        similar_asserts::assert_eq!(first, Term::small(arinsal_term::MIN_SMALL).unwrap());
        let block = process.recv_marker_block().unwrap();
        similar_asserts::assert_eq!(
            process.heap.abi.sig_qs.recv_mrk_blk.cast_const(),
            std::ptr::from_ref(block).cast()
        );
        process.c_p().remove_message();
        assert!(process.heap.abi.sig_qs.recv_mrk_blk.is_null());
        process.msgq().push_back_term(Term::small(8).unwrap());
        similar_asserts::assert_eq!(first == process.c_p().reserve_receive_marker(), false);
    }

    #[test]
    fn marker_ids_continue_as_bignums_past_the_small_range() {
        let mut process = crate::boot::test_empty_process();
        process.msgq().push_back_term(Term::small(7).unwrap());
        process.heap.abi.uniq = arinsal_term::MAX_SMALL - arinsal_term::MIN_SMALL + 1;
        let marker = process.c_p().reserve_receive_marker();
        similar_asserts::assert_eq!(marker.as_small(), None);
        similar_asserts::assert_eq!(
            arinsal_term::raw::bignum_to_i128(marker).and_then(|value| i64::try_from(value).ok()),
            Some(arinsal_term::MAX_SMALL + 1)
        );
        similar_asserts::assert_eq!(
            process.heap.abi.uniq,
            arinsal_term::MAX_SMALL - arinsal_term::MIN_SMALL + 2
        );
    }

    #[test]
    fn a_marker_bound_to_a_ref_is_found_by_a_copy_of_the_ref() {
        // Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_msgq_eq_recv_mark_id__): a ref
        // matches the marker's ref by its words, wherever the copy lives.
        let mut process = crate::boot::test_empty_process();
        process.msgq().push_back_term(Term::small(1).unwrap());
        let marker = process.c_p().reserve_receive_marker();
        let reference = crate::signals::reference(&mut process.c_p(), 7);
        let other = crate::signals::reference(&mut process.c_p(), 8);
        let copy = {
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            arinsal_term::copy_struct(reference, &mut heap, arinsal_term::size_object(reference))
        };
        assert_ne!(copy, reference);
        process.c_p().bind_receive_marker(marker, reference);
        let blk = process.recv_marker_block().unwrap();
        assert!(blk.find(copy).is_some());
        assert!(blk.find(other).is_none());
        process.c_p().clear_receive_marker(copy);
        assert!(
            process
                .recv_marker_block()
                .unwrap()
                .find(reference)
                .is_none()
        );
    }

    #[test]
    fn marker_count_stays_bounded_through_100k_call_cycles() {
        let mut process = crate::boot::test_empty_process();
        for i in 0..100_000 {
            process.msgq().push_back_term(Term::small(i).unwrap());
            let marker = process.c_p().reserve_receive_marker();
            // Bound to a non-reference: the marker is unused and reused first.
            process
                .c_p()
                .bind_receive_marker(marker, Term::atom(arinsal_term::atoms::UNDEFINED));
            let live = process.recv_marker_block().map_or(0, |markers| {
                markers
                    .refs
                    .iter()
                    .filter(|&&term| {
                        term != Term::atom(arinsal_term::atoms::FREE)
                            && term != Term::atom(arinsal_term::atoms::UNDEFINED)
                    })
                    .count()
            });
            assert!(live <= MARKER_SLOTS);
            process.c_p().remove_message();
        }
        // The leading markers went with the last message.
        assert!(process.heap.abi.sig_qs.recv_mrk_blk.is_null());
        assert!(process.msgq().is_empty());
    }

    #[test]
    fn prio_exit_is_received_before_an_ordinary_message_already_in_the_queue() {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:4745-4749 (handle_exit_signal:
        // insert_prepared_prio_msg) and :2331 (erts_msgq_set_save_first after unlink): a
        // priority EXIT is at save ahead of an ordinary message already in the inner queue;
        // after it is received, save is the ordinary message, not a prio-queue marker.
        let mut process = crate::boot::test_empty_process();
        let first = Term::small(1).unwrap();
        let exit = Term::small(2).unwrap();
        process.msgq().push_back_term(first);
        process.c_p().prio_item_added(super::PrioItemType::Link);
        let mut node = crate::erts_alloc_message(0);
        // handle_exit_signal: the EXIT message of a signal without a token.
        let words = node.message_words_mut();
        words.term = exit;
        words.set_token(Term::NIL);
        node.set_from(Term::atom(arinsal_term::atoms::SYSTEM));
        process.c_p().insert_prio_message(node);
        {
            let mut c_p = process.c_p();
            let (heap, _, psd) = c_p.rootset_mut();
            Process::prio_item_deleted(&mut heap.abi.sig_qs, psd, super::PrioItemType::Link);
        }
        similar_asserts::assert_eq!(
            process.msgq().peek().map(|message| message.term),
            Some(exit)
        );
        process.c_p().remove_message();
        similar_asserts::assert_eq!(
            process.msgq().peek().map(|message| message.term),
            Some(first)
        );
        process.c_p().remove_message();
        assert!(process.msgq().peek().is_none());
    }

    #[test]
    fn remove_first_message_clears_save_end_so_a_prio_exit_is_at_save() {
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1167
        // (erts_msgq_unlink_msg_set_save_first) and erl_proc_sig_queue.h:2366, OTP-29.1.1:
        // a scheduled port-op reply sets SAVE_INFO_LAST; receiving it must restore FIRST
        // so insert_prepared_prio_msg retargets save ahead of an ordinary message.
        let mut process = crate::boot::test_empty_process();
        let reply = Term::small(0).unwrap();
        let first = Term::small(1).unwrap();
        let exit = Term::small(2).unwrap();
        process.c_p().msgq_set_save_end();
        process.msgq().push_back_term(reply);
        process.c_p().remove_message();
        process.msgq().push_back_term(first);
        process.c_p().prio_item_added(super::PrioItemType::Link);
        let mut node = crate::erts_alloc_message(0);
        // handle_exit_signal: the EXIT message of a signal without a token.
        let words = node.message_words_mut();
        words.term = exit;
        words.set_token(Term::NIL);
        node.set_from(Term::atom(arinsal_term::atoms::SYSTEM));
        process.c_p().insert_prio_message(node);
        {
            let mut c_p = process.c_p();
            let (heap, _, psd) = c_p.rootset_mut();
            Process::prio_item_deleted(&mut heap.abi.sig_qs, psd, super::PrioItemType::Link);
        }
        similar_asserts::assert_eq!(
            process.msgq().peek().map(|message| message.term),
            Some(exit)
        );
        process.c_p().remove_message();
        similar_asserts::assert_eq!(
            process.msgq().peek().map(|message| message.term),
            Some(first)
        );
        process.c_p().remove_message();
        assert!(process.msgq().peek().is_none());
    }
}
