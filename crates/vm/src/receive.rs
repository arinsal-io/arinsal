//! Port of `erts/emulator/beam/erl_proc_sig_queue.c`, OTP-29.1.1.
//! Selective receive state owned by the running process: the receive marker block and the
//! save pointer operations of the message queue.

use crate::process::{Message, MessageNode, SaveField, queued_term};
use crate::{Process, VmError};
use arinsal_sched::{
    Event, RECV_MARKER_TYPE_PRIO_Q_CONT, RECV_MARKER_TYPE_PRIO_Q_END, RECV_MARKER_TYPE_RECV,
    RECV_MARKER_TYPE_YIELD, RecvMarker,
};
use arinsal_term::{Term, TermBuilder};
use num_traits::ToPrimitive;
use std::sync::atomic::Ordering;

// Port of erts/emulator/beam/erl_message.h:322 (ERTS_RECV_MARKER_BLOCK_SIZE)
// and erl_proc_sig_queue.h:276 (ERTS_RECV_MARKER_PASS_MAX), OTP-29.1.1.
const MARKER_SLOTS: usize = 8;
const MARKER_PASS_MAX: i8 = 4;

type Marker = RecvMarker<Event<Message>>;

/// A marker node never becomes a signal value: the queues hand marker nodes back to the
/// block (`ERTS_SIG_Q_OP_RECV_MARK` is handled on the node itself).
fn marker_value(_: std::ptr::NonNull<u8>) -> Event<Message> {
    unreachable!("a receive marker node has no signal value")
}

/// Decode the small or bignum integer held in `ErtsRecvMarkerBlock.ref`.
// Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_msgq_eq_recv_mark_id__), OTP-29.1.1.
fn marker_id(term: Term) -> Option<i64> {
    term.as_small()
        .or_else(|| arinsal_term::raw::big_value(term).and_then(|value| value.to_i64()))
}

/// `ErtsRecvMarkerBlock`: the receive markers of a process, allocated when the first is.
// Port of erts/emulator/beam/erl_message.h:324-332 (ErtsRecvMarkerBlock), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ReceiveMarkers {
    refs: [Term; MARKER_SLOTS],
    marker: [Marker; MARKER_SLOTS],
    free_ix: i8,
    used_ix: i8,
    unused: i8,
    pending_set_save_ix: i8,
    set_save_ix: i8,
}

impl ReceiveMarkers {
    /// A block with marker 0 available and the rest on the free list.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4102 (recv_marker_alloc_block),
    // OTP-29.1.1.
    fn new_block() -> Box<Self> {
        let mut blk = Box::new(Self {
            refs: [Term::atom(arinsal_term::atoms::FREE); MARKER_SLOTS],
            marker: Default::default(),
            free_ix: 1,
            used_ix: 0,
            unused: 0,
            pending_set_save_ix: -1,
            set_save_ix: -1,
        });
        blk.marker[0].next_ix = 0;
        blk.marker[0].prev_ix = 0;
        for ix in 1..MARKER_SLOTS {
            blk.marker[ix].next_ix = if ix == MARKER_SLOTS - 1 {
                -1
            } else {
                ix as i8 + 1
            };
        }
        blk
    }

    /// The index of the marker at `addr`.
    fn ix_of(&self, addr: usize) -> usize {
        let base = self.marker.as_ptr() as usize;
        let ix = (addr - base) / std::mem::size_of::<Marker>();
        debug_assert!(ix < MARKER_SLOTS && std::ptr::from_ref(&self.marker[ix]) as usize == addr);
        ix
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.h (erts_msgq_eq_recv_mark_id__), OTP-29.1.1.
    fn find(&self, id: Term) -> Option<usize> {
        self.refs
            .iter()
            .position(|&term| arinsal_term::exact_eq(term, id))
    }

    /// Add the `ref[0..ERTS_RECV_MARKER_BLOCK_SIZE]` range to the collector's root set.
    // Port of erts/emulator/beam/erl_gc.c (setup_rootset, offset_rootset), OTP-29.1.1.
    pub(crate) fn append_gc_root_slots<'a>(&'a mut self, roots: &mut arinsal_term::GcRootSet<'a>) {
        roots.push(&mut self.refs);
    }

    /// `ERTS_PROC_SIG_RECV_MARK_CLEAR_PENDING_SET_SAVE__`.
    fn clear_pending_set_save(&mut self) {
        if self.pending_set_save_ix >= 0 {
            let ix = self.pending_set_save_ix as usize;
            debug_assert!(self.marker[ix].in_msgq == 0 && self.marker[ix].set_save != 0);
            self.marker[ix].set_save = 0;
            self.pending_set_save_ix = -1;
        }
    }

    /// Return marker `ix` to the free list; `true` when it was the last allocated marker and
    /// the block is to be freed.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3999 (recv_marker_deallocate),
    // OTP-29.1.1.
    fn deallocate(&mut self, ix: usize) -> bool {
        debug_assert_eq!(self.marker[ix].mark_type, RECV_MARKER_TYPE_RECV);
        let nix = self.marker[ix].next_ix;
        if nix as usize == ix {
            return true;
        }
        let pix = self.marker[ix].prev_ix;
        if self.refs[ix] == Term::atom(arinsal_term::atoms::UNDEFINED) {
            self.unused -= 1;
        }
        self.marker[pix as usize].next_ix = nix;
        self.marker[nix as usize].prev_ix = pix;
        if self.used_ix as usize == ix {
            self.used_ix = nix;
        }
        self.marker[ix].next_ix = self.free_ix;
        self.free_ix = ix as i8;
        self.refs[ix] = Term::atom(arinsal_term::atoms::FREE);
        false
    }

    #[cfg(any(test, feature = "pf-mem-counters"))]
    pub(crate) fn len(&self) -> usize {
        self.refs
            .iter()
            .filter(|&&term| {
                term != Term::atom(arinsal_term::atoms::FREE)
                    && term != Term::atom(arinsal_term::atoms::UNDEFINED)
            })
            .count()
    }
}

/// `sig_qs.flags` bits of the prio queue (erl_process.h:1675-1677).
pub(crate) const FS_PRIO_MQ_SAVE: u32 = 1 << 0;
pub(crate) const FS_PRIO_MQ_END_MARK: u32 = 1 << 1;
/// `FS_PRIO_MQ`: the prio queue is installed (priority items exist).
pub(crate) const FS_PRIO_MQ: u32 = 1 << 4;
/// `FS_FLUSHING_SIGS`: currently flushing signals (erl_process.h:1666).
pub(crate) const FS_FLUSHING_SIGS: u32 = 1 << 7;
/// `FS_FLUSHED_SIGS`: flushing of signals completed (erl_process.h:1667).
pub(crate) const FS_FLUSHED_SIGS: u32 = 1 << 8;
/// The save info of `sig_qs.flags` (erl_process.h:1705-1710): how the save pointer was set.
const FS_SET_SAVE_INFO_MASK: u32 = 3 << 2;
const FS_SET_SAVE_INFO_FIRST: u32 = 0;
const FS_SET_SAVE_INFO_RCVM: u32 = 1 << 2;
const FS_SET_SAVE_INFO_MARK: u32 = 2 << 2;
const FS_SET_SAVE_INFO_LAST: u32 = 3 << 2;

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

/// The receive marker block, taken out of the process cold part while its queue is updated.
#[derive(Default)]
struct Markers {
    blk: Option<Box<ReceiveMarkers>>,
}

/// Which marker a marker node is.
enum WhichMarker {
    Recv(usize),
    PrioEnd,
    PrioCont,
}

impl Markers {
    fn which(&self, addr: usize, pq: Option<&PrioQInfo>) -> WhichMarker {
        if let Some(pq) = pq {
            if std::ptr::from_ref(&pq.marker[PRIO_Q_MARK_END]) as usize == addr {
                return WhichMarker::PrioEnd;
            }
            if std::ptr::from_ref(&pq.marker[PRIO_Q_MARK_CONT]) as usize == addr {
                return WhichMarker::PrioCont;
            }
        }
        WhichMarker::Recv(
            self.blk
                .as_ref()
                .expect("a queued marker has its block")
                .ix_of(addr),
        )
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c:9138-9297, OTP-29.1.1.
fn contains_reference(term: &arinsal_etf::OwnedTerm, reference: u64) -> bool {
    use arinsal_etf::OwnedTerm;

    match term {
        OwnedTerm::Ref {
            node,
            creation: 0,
            ids,
        } if node == "nonode@nohost"
            && ids.len() == 3
            && arinsal_sched::unique::ordinary_ref_key([ids[0], ids[1], ids[2]]) == reference =>
        {
            true
        }
        OwnedTerm::List { elems, tail } => {
            elems.iter().any(|term| contains_reference(term, reference))
                || contains_reference(tail, reference)
        }
        OwnedTerm::Tuple(elements) => elements
            .iter()
            .any(|term| contains_reference(term, reference)),
        OwnedTerm::Map(pairs) => pairs.iter().any(|(key, value)| {
            contains_reference(key, reference) || contains_reference(value, reference)
        }),
        OwnedTerm::Fun { pid, free_vars, .. } => {
            contains_reference(pid, reference)
                || free_vars
                    .iter()
                    .any(|term| contains_reference(term, reference))
        }
        OwnedTerm::Record { fields, .. } => fields
            .iter()
            .any(|(_, term)| contains_reference(term, reference)),
        _ => false,
    }
}

impl Process {
    fn take_markers(&mut self) -> Markers {
        let blk = self.receive_marker_block.take();
        Markers { blk }
    }

    fn put_markers(&mut self, markers: Markers) {
        let block = markers.blk;
        let block_ptr = block
            .as_deref()
            .map_or(0, |block| std::ptr::from_ref(block) as usize);
        self.receive_marker_block = block;
        self.heap.abi.sig_qs.recv_mrk_blk = block_ptr;
    }

    /// Run `f` with the receive marker block taken out; the prio queue stays in the PSD.
    fn with_markers<R>(&mut self, f: impl FnOnce(&mut Self, &mut Markers) -> R) -> R {
        let mut markers = self.take_markers();
        let result = f(self, &mut markers);
        self.put_markers(markers);
        result
    }

    /// Run `f` with the marker block taken out of the process.
    fn with_marker_block<R>(
        &mut self,
        f: impl FnOnce(&mut Self, &mut Option<Box<ReceiveMarkers>>) -> R,
    ) -> R {
        self.with_markers(|process, markers| f(process, &mut markers.blk))
    }

    fn save_info(&self) -> u32 {
        self.inbox.flags() & FS_SET_SAVE_INFO_MASK
    }

    fn set_save_info(&mut self, info: u32) {
        let flags = self.inbox.flags_mut();
        *flags = (*flags & !FS_SET_SAVE_INFO_MASK) | info;
    }

    /// Remove a queued priority marker and clear its queue state.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9065 (destroy_prio_q_info), OTP-29.1.1.
    fn remove_prio_q_marker(&mut self, which: usize) {
        let (psd, inbox) = (&mut self.psd, &mut self.inbox);
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
        )
        .expect("prio queue info");
        inbox.entries.remove_marker(&mut pq.marker[which]);
        pq.marker[which].in_msgq = 0;
        pq.marker[which].in_sigq = 0;
    }

    /// `destroy_prio_q_info`: the prio queue markers leave the message queue and the info is
    /// freed; outside process termination only once no priority item and no prio queue
    /// end marker is left.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9065 (destroy_prio_q_info), OTP-29.1.1.
    fn destroy_prio_q_info(&mut self, markers: &mut Markers, terminating: bool) {
        debug_assert!(terminating || *self.inbox.flags_mut() & FS_PRIO_MQ_SAVE == 0);
        debug_assert!(terminating || *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK == 0);
        debug_assert!(
            terminating || {
                crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                    &self.psd,
                    crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                )
                .is_some_and(|pq| pq.refc == 0)
            }
        );
        for which in [PRIO_Q_MARK_END, PRIO_Q_MARK_CONT] {
            let in_msgq = crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                &self.psd,
                crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
            )
            .expect("prio queue info")
            .marker[which]
                .in_msgq
                != 0;
            if in_msgq {
                self.remove_prio_q_marker(which);
            }
        }
        let pq = crate::proc_create::raw::erts_psd_set::<PrioQInfo>(
            &mut self.psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
            None,
        )
        .expect("prio queue info");
        drop(pq);
        if let Some(blk) = markers.blk.as_mut() {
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
        markers: &mut Markers,
        mut field: SaveField,
        leading: bool,
    ) -> SaveField {
        while let Some(addr) = self.inbox.entries.marker_at(field) {
            let pq = crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                &self.psd,
                crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
            );
            match markers.which(addr, pq) {
                WhichMarker::Recv(ix) => {
                    let b = markers.blk.as_mut().expect("a queued marker has its block");
                    match b.marker[ix].mark_type {
                        RECV_MARKER_TYPE_RECV => {
                            let dequeue = leading || {
                                b.marker[ix].pass += 1;
                                b.marker[ix].pass > MARKER_PASS_MAX
                            };
                            if !dequeue {
                                field = b.marker[ix].next_field();
                                continue;
                            }
                            debug_assert!(b.marker[ix].in_sigq > 0 && b.marker[ix].in_msgq != 0);
                            self.inbox.entries.remove_marker(&mut b.marker[ix]);
                            let marker = &mut b.marker[ix];
                            marker.in_prioq = 0;
                            marker.in_msgq = 0;
                            marker.in_sigq = 0;
                            if b.deallocate(ix) {
                                self.heap.abi.sig_qs.recv_mrk_blk = 0;
                                markers.blk = None;
                            }
                        }
                        RECV_MARKER_TYPE_YIELD => field = b.marker[ix].next_field(),
                        kind => unreachable!("marker type {kind} in the marker block"),
                    }
                }
                WhichMarker::PrioEnd => {
                    if leading && self.save_info() == FS_SET_SAVE_INFO_FIRST {
                        // Empty prio queue; remove the end marker. The info stays while
                        // priority items keep the prio queue installed.
                        *self.inbox.flags_mut() &= !(FS_PRIO_MQ_SAVE | FS_PRIO_MQ_END_MARK);
                        if *self.inbox.flags_mut() & FS_PRIO_MQ != 0 {
                            self.remove_prio_q_marker(PRIO_Q_MARK_END);
                        } else {
                            self.destroy_prio_q_info(markers, false);
                        }
                    } else {
                        *self.inbox.flags_mut() &= !FS_PRIO_MQ_SAVE;
                        if self.save_info() != FS_SET_SAVE_INFO_FIRST {
                            return self.msgq_pass_recv_markers_prioq_end(markers);
                        }
                        field = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
                            &mut self.psd,
                            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                        )
                        .expect("prio queue info")
                        .marker[PRIO_Q_MARK_END]
                            .next_field();
                    }
                }
                WhichMarker::PrioCont => {
                    self.remove_prio_q_marker(PRIO_Q_MARK_CONT);
                }
            }
        }
        field
    }

    /// The end of the prio queue was reached: continue where the save pointer was before
    /// the prio queue got its messages.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4484 (msgq_pass_recv_markers_prioq_end),
    // OTP-29.1.1.
    fn msgq_pass_recv_markers_prioq_end(&mut self, markers: &mut Markers) -> SaveField {
        let field = match self.save_info() {
            FS_SET_SAVE_INFO_MARK => {
                let (saved, field) = crate::proc_create::raw::erts_psd_get::<PrioQInfo>(
                    &self.psd,
                    crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                )
                .map(|pq| (pq.saved_save_info, pq.marker[PRIO_Q_MARK_CONT].prev_next()))
                .expect("prio queue info");
                self.remove_prio_q_marker(PRIO_Q_MARK_CONT);
                self.set_save_info(saved);
                field
            }
            FS_SET_SAVE_INFO_RCVM => {
                let blk = markers.blk.as_mut().expect("a receive marker block");
                let ix = blk.set_save_ix as usize;
                if blk.marker[ix].in_msgq != 0 {
                    blk.marker[ix].next_field()
                } else {
                    self.recv_marker_pending_set_save(blk, ix);
                    self.inbox.entries.last_field()
                }
            }
            _ => unreachable!("invalid message queue state at the end of the prio queue"),
        };
        self.msgq_pass_recv_markers(markers, field, false)
    }

    /// Pass the markers at the save pointer, if any (`erts_msgq_pass_recv_markers`).
    #[inline(always)]
    pub(crate) fn pass_markers_at_save(&mut self) {
        let save = self.inbox.entries.save_field();
        if self.inbox.entries.marker_at(save).is_some() {
            self.with_markers(|process, markers| {
                let field = process.msgq_pass_recv_markers(markers, save, false);
                process.inbox.pass_save_to(field);
            });
        }
    }

    /// `erts_msgq_set_save_first`: leave the receive; leading markers are passed (receive
    /// markers removed, an empty prio queue's end marker too).
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2331 (erts_msgq_set_save_first) and
    // erl_proc_sig_queue.c:4591 (erts_msgq_remove_leading_recv_markers_set_save_first),
    // OTP-29.1.1.
    pub(crate) fn msgq_set_save_first(&mut self) {
        if let Some(blk) = self.receive_marker_block.as_mut() {
            blk.clear_pending_set_save();
        }
        if *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK != 0 {
            *self.inbox.flags_mut() |= FS_PRIO_MQ_SAVE;
        }
        self.set_save_info(FS_SET_SAVE_INFO_FIRST);
        self.inbox.set_save_first();
        let first = self.inbox.entries.save_field();
        if self.inbox.entries.marker_at(first).is_some() {
            self.with_markers(|process, markers| {
                let field = process.msgq_pass_recv_markers(markers, first, true);
                process.inbox.pass_save_to(field);
            });
        }
    }

    /// `erts_msgq_set_save_end`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2397, OTP-29.1.1 (the caller fetched).
    pub(crate) fn msgq_set_save_end(&mut self) {
        if self.sig_cont_empty() {
            self.inbox.set_save_end();
            *self.inbox.flags_mut() &= !FS_PRIO_MQ_SAVE;
        } else {
            self.recv_marker_create_insert_set_save();
        }
        self.set_save_info(FS_SET_SAVE_INFO_LAST);
    }

    /// Link a priority message at the end of the prio queue; a save pointer outside the prio
    /// queue moves before it, a marker remembering where to continue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9300
    // (insert_prepared_prio_msg_attached), OTP-29.1.1.
    pub(crate) fn insert_prio_message(&mut self, node: MessageNode) -> Result<Term, VmError> {
        let message = queued_term(&node);
        let mut markers = self.take_markers();
        let result = self.insert_prio_message_with(&mut markers, node, message);
        self.put_markers(markers);
        result.map(|()| message)
    }

    fn insert_prio_message_with(
        &mut self,
        markers: &mut Markers,
        node: MessageNode,
        message: Term,
    ) -> Result<(), VmError> {
        let empty_prio_q = *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK == 0;
        if let Some(blk) = markers.blk.as_mut() {
            // References of receive markers seen in this prio message (`in_prioq`).
            let mut owned = None;
            for ix in 0..MARKER_SLOTS {
                if empty_prio_q {
                    blk.marker[ix].in_prioq = 0;
                }
                if let Some(reference) = crate::signals::ref_id(blk.refs[ix])
                    && blk.marker[ix].in_sigq != 0
                    && blk.marker[ix].in_prioq == 0
                {
                    if owned.is_none() {
                        owned = Some(arinsal_term::to_owned(message).map_err(|error| {
                            VmError::Unsupported(format!(
                                "priority marker message copy ({:?}): {error:?}",
                                message.classify()
                            ))
                        })?);
                    }
                    if contains_reference(owned.as_ref().expect("copied"), reference) {
                        blk.marker[ix].in_prioq = 1;
                    }
                }
            }
        }
        debug_assert!(*self.inbox.flags_mut() & FS_PRIO_MQ != 0);
        let (psd, inbox) = (&mut self.psd, &mut self.inbox);
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            psd,
            crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
        )
        .expect("a priority message needs an installed prio queue");
        if *inbox.flags_mut() & FS_PRIO_MQ_SAVE == 0 {
            let save_info = *inbox.flags_mut() & FS_SET_SAVE_INFO_MASK;
            let set_save = match save_info {
                FS_SET_SAVE_INFO_FIRST => true,
                FS_SET_SAVE_INFO_LAST => false,
                FS_SET_SAVE_INFO_RCVM => markers
                    .blk
                    .as_ref()
                    .is_some_and(|blk| blk.marker[blk.set_save_ix as usize].in_prioq != 0),
                _ => unreachable!("save mark set while save is outside the prio queue"),
            };
            if empty_prio_q {
                let first = inbox.entries.first_field();
                inbox.entries.insert_marker_at(
                    first,
                    &mut pq.marker[PRIO_Q_MARK_END],
                    marker_value,
                );
                *inbox.flags_mut() |= FS_PRIO_MQ_END_MARK;
            }
            if set_save {
                if pq.marker[PRIO_Q_MARK_CONT].in_msgq != 0 {
                    inbox
                        .entries
                        .remove_marker(&mut pq.marker[PRIO_Q_MARK_CONT]);
                    pq.marker[PRIO_Q_MARK_CONT].in_msgq = 0;
                    pq.marker[PRIO_Q_MARK_CONT].in_sigq = 0;
                }
                let save = inbox.entries.save_field();
                inbox.entries.insert_marker_at(
                    save,
                    &mut pq.marker[PRIO_Q_MARK_CONT],
                    marker_value,
                );
                pq.saved_save_info = save_info;
                let flags = inbox.flags_mut();
                *flags = (*flags & !FS_SET_SAVE_INFO_MASK) | FS_SET_SAVE_INFO_MARK;
                let end = pq.marker[PRIO_Q_MARK_END].prev_next();
                inbox.entries.set_save_field(end);
                *inbox.flags_mut() |= FS_PRIO_MQ_SAVE;
            }
        }
        inbox
            .entries
            .insert_before_marker(&mut pq.marker[PRIO_Q_MARK_END], node);
        Ok(())
    }

    /// `erts_proc_sig_prio_item_added`: a priority alias, link or monitor was created; the
    /// first one installs the prio queue (its info is created unless a prio queue end marker
    /// still holds it).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:9543 (erts_proc_sig_prio_item_added),
    // OTP-29.1.1.
    pub(crate) fn prio_item_added(&mut self, item: PrioItemType) {
        if *self.inbox.flags_mut() & FS_PRIO_MQ == 0 {
            *self.inbox.flags_mut() |= FS_PRIO_MQ;
            if *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK == 0 {
                let previous = crate::proc_create::raw::erts_psd_set::<PrioQInfo>(
                    &mut self.psd,
                    crate::proc_create::raw::ERTS_PSD_PRIO_Q_INFO,
                    Some(PrioQInfo::new()),
                );
                debug_assert!(previous.is_none());
            }
        }
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            &mut self.psd,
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
    pub(crate) fn prio_item_deleted(&mut self, item: PrioItemType) {
        debug_assert!(*self.inbox.flags_mut() & FS_PRIO_MQ != 0);
        let pq = crate::proc_create::raw::erts_psd_get_mut::<PrioQInfo>(
            &mut self.psd,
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
            *self.inbox.flags_mut() &= !FS_PRIO_MQ;
            if *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK == 0 {
                self.with_markers(|process, markers| process.destroy_prio_q_info(markers, false));
            }
        }
    }

    /// The prio queue info of a terminating process goes away first
    /// (`erts_proc_sig_handle_exit`); priority items deleted while exiting do not count down.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:7270-7271 (erts_proc_sig_handle_exit),
    // OTP-29.1.1.
    pub(crate) fn destroy_prio_q_info_terminating(&mut self) {
        if *self.inbox.flags_mut() & (FS_PRIO_MQ | FS_PRIO_MQ_END_MARK) != 0 {
            self.with_markers(|process, markers| process.destroy_prio_q_info(markers, true));
        }
    }

    /// Allocate a marker for `uniq`: a free one, or the least recently allocated (preferably
    /// unused) one that is in the message queue. `None` when every marker waits in the
    /// middle queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4148 (recv_marker_reuse) and 4243
    // (recv_marker_alloc), OTP-29.1.1.
    fn recv_marker_alloc(&mut self, blk: &mut Option<Box<ReceiveMarkers>>) -> Option<usize> {
        let Some(b) = blk.as_mut() else {
            let block = ReceiveMarkers::new_block();
            self.heap.abi.sig_qs.recv_mrk_blk = std::ptr::from_ref(block.as_ref()) as usize;
            *blk = Some(block);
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
            self.inbox.entries.remove_marker(&mut b.marker[ix]);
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
    fn recv_marker_insert(&mut self, blk: &mut ReceiveMarkers, ix: usize, setting: bool) {
        let cont = !self.sig_cont().is_empty();
        let marker = &mut blk.marker[ix];
        marker.mark_type = RECV_MARKER_TYPE_RECV;
        marker.pass = 0;
        marker.set_save = 0;
        marker.in_sigq = 1;
        marker.in_prioq = 0;
        if !cont {
            marker.in_msgq = 1;
            self.inbox.entries.push_back(marker.signal(marker_value));
            if !setting && self.inbox.entries.save_field() == marker.prev_next() {
                // A marker that just entered the message queue through the middle queue.
                marker.pass += 1;
                let last = self.inbox.entries.last_field();
                self.inbox.pass_save_to(last);
            }
        } else {
            marker.in_msgq = 0;
            self.sig_cont_mut()
                .push_back_node(marker.signal(marker_value));
        }
    }

    /// Insert a receive marker after everything fetched so far, or `undefined` when both the
    /// message queue and the middle signal queue are empty or no marker can be had. The
    /// caller fetched the outer queue first.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2226 (erts_msgq_recv_marker_insert)
    // and erl_proc_sig_queue.c:4366 (erts_msgq_recv_marker_create_insert), OTP-29.1.1.
    pub(crate) fn reserve_receive_marker(&mut self) -> Result<Term, VmError> {
        let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
        if self.sig_cont().is_empty() && self.inbox.is_empty() {
            return Ok(undefined);
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:4084 (recv_marker_uniq), OTP-29.1.1.
        let id = arinsal_term::MIN_SMALL.wrapping_add(self.uniq_counter);
        let inserted = self.with_marker_block(|process, blk| -> Result<Option<Term>, VmError> {
            let Some(ix) = process.recv_marker_alloc(blk) else {
                return Ok(None);
            };
            let id_term = TermBuilder::new(&mut process.heap)
                .int_from_i64(id)
                .map_err(|_| crate::natives::erl_process::system_limit())?;
            process.uniq_counter = process.uniq_counter.wrapping_add(1);
            blk.as_mut().expect("allocated").refs[ix] = id_term;
            process.recv_marker_insert(blk.as_mut().expect("allocated"), ix, false);
            Ok(Some(id_term))
        })?;
        Ok(inserted.unwrap_or(undefined))
    }

    /// Insert a marker into the middle queue that sets the save pointer when it enters the
    /// message queue and is removed there.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:4380
    // (erts_msgq_recv_marker_create_insert_set_save), OTP-29.1.1.
    pub(crate) fn recv_marker_create_insert_set_save(&mut self) {
        self.with_markers(|process, markers| {
            let Some(ix) = process.recv_marker_alloc(&mut markers.blk) else {
                return;
            };
            markers.blk.as_mut().expect("allocated").refs[ix] = Term::NIL;
            process.recv_marker_insert(markers.blk.as_mut().expect("allocated"), ix, true);
            process.recv_marker_set_save(markers, ix);
            let b = markers.blk.as_mut().expect("allocated");
            debug_assert!(b.marker[ix].in_msgq == 0 && b.marker[ix].set_save != 0);
            b.marker[ix].in_sigq = -1;
        });
    }

    /// Whether the middle signal queue is empty (`!c_p->sig_qs.cont`).
    pub(crate) fn sig_cont_empty(&self) -> bool {
        self.sig_cont().is_empty()
    }

    /// `ERTS_SIG_Q_OP_RECV_MARK`: a marker taken from the middle queue enters the message
    /// queue, or is deallocated when marked for removal; a pending set-save is applied.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:6893-6945, OTP-29.1.1.
    pub(crate) fn recv_marker_enter_msgq(
        &mut self,
        node: arinsal_sched::OwnedSignal<Event<Message>>,
    ) {
        let addr = RecvMarker::from_signal(node);
        self.with_marker_block(|process, blk| {
            let b = blk.as_mut().expect("a queued marker has its block");
            let ix = b.ix_of(addr);
            if b.marker[ix].in_sigq < 0 {
                if b.marker[ix].set_save != 0 {
                    process.inbox.set_save_end();
                    b.pending_set_save_ix = -1;
                    // All receive markers are outside of the prio queue.
                    *process.inbox.flags_mut() &= !FS_PRIO_MQ_SAVE;
                }
                let marker = &mut b.marker[ix];
                marker.in_prioq = 0;
                marker.in_msgq = 0;
                marker.in_sigq = 0;
                marker.set_save = 0;
                if b.deallocate(ix) {
                    process.heap.abi.sig_qs.recv_mrk_blk = 0;
                    *blk = None;
                }
            } else {
                let marker = &mut b.marker[ix];
                marker.in_msgq = 1;
                process.inbox.entries.push_back(marker.signal(marker_value));
                if marker.set_save != 0 {
                    marker.set_save = 0;
                    // `save = &markp->sig.common.next`: the marker is the last node.
                    process.inbox.set_save_end();
                    b.pending_set_save_ix = -1;
                    *process.inbox.flags_mut() &= !FS_PRIO_MQ_SAVE;
                }
            }
        });
    }

    /// `erts_msgq_recv_marker_bind`: a non-reference leaves the marker unused.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2238, OTP-29.1.1.
    pub(crate) fn bind_receive_marker(&mut self, marker: Term, reference: Term) {
        if marker_id(marker).is_some()
            && let Some(blk) = self.receive_marker_block.as_mut()
            && let Some(ix) = blk.find(marker)
        {
            match crate::signals::ref_id(reference) {
                Some(_) => blk.refs[ix] = reference,
                None => {
                    blk.unused += 1;
                    blk.refs[ix] = Term::atom(arinsal_term::atoms::UNDEFINED);
                    blk.marker[ix].pass = MARKER_PASS_MAX;
                }
            }
        }
    }

    /// `erts_msgq_recv_marker_clear`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2203, OTP-29.1.1.
    pub(crate) fn clear_receive_marker(&mut self, term: Term) {
        if marker_id(term).is_none() && crate::signals::ref_id(term).is_none() {
            return;
        }
        if let Some(blk) = self.receive_marker_block.as_mut()
            && let Some(ix) = blk.find(term)
        {
            blk.unused += 1;
            blk.refs[ix] = Term::atom(arinsal_term::atoms::UNDEFINED);
            blk.marker[ix].pass = MARKER_PASS_MAX;
        }
    }

    /// `erts_msgq_recv_marker_pending_set_save__`: the marker is still in the middle queue;
    /// save at the end of the message queue so that `loop_rec` handles signals, and set the
    /// save pointer when the marker enters the message queue.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2123, OTP-29.1.1.
    fn recv_marker_pending_set_save(&mut self, blk: &mut ReceiveMarkers, ix: usize) {
        self.inbox.set_save_end();
        // Save past the prio queue.
        *self.inbox.flags_mut() &= !FS_PRIO_MQ_SAVE;
        blk.marker[ix].set_save = 1;
        debug_assert_eq!(blk.pending_set_save_ix, -1);
        blk.pending_set_save_ix = ix as i8;
    }

    /// `erts_msgq_recv_marker_set_save__`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2151, OTP-29.1.1.
    fn recv_marker_set_save(&mut self, markers: &mut Markers, ix: usize) {
        let blk = markers.blk.as_mut().expect("a receive marker block");
        blk.clear_pending_set_save();
        debug_assert!(blk.marker[ix].set_save == 0 && blk.marker[ix].in_sigq != 0);
        if blk.marker[ix].in_msgq == 0 {
            self.recv_marker_pending_set_save(blk, ix);
        } else {
            let field = if blk.marker[ix].in_prioq != 0
                && *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK != 0
            {
                // Messages with the reference were seen in the prio queue: scan it first.
                *self.inbox.flags_mut() |= FS_PRIO_MQ_SAVE;
                self.inbox.entries.first_field()
            } else {
                // The prio queue is empty or has no message with the reference.
                blk.marker[ix].in_prioq = 0;
                *self.inbox.flags_mut() &= !FS_PRIO_MQ_SAVE;
                blk.marker[ix].next_field()
            };
            let field = if self.inbox.entries.marker_at(field).is_some() {
                self.msgq_pass_recv_markers(markers, field, false)
            } else {
                field
            };
            self.inbox.set_save_field(field);
        }
        self.set_save_info(FS_SET_SAVE_INFO_RCVM);
        if let Some(blk) = markers.blk.as_mut() {
            blk.set_save_ix = ix as i8;
        }
    }

    /// `erts_msgq_recv_marker_set_save`: move the save pointer past the marker of
    /// `reference`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h:2281, OTP-29.1.1.
    pub(crate) fn use_receive_marker(&mut self, term: Term) {
        if crate::signals::ref_id(term).is_none() {
            return;
        }
        self.with_markers(|process, markers| {
            let Some(ix) = markers.blk.as_ref().and_then(|blk| blk.find(term)) else {
                return;
            };
            process.recv_marker_set_save(markers, ix);
        });
    }

    pub(crate) fn loop_rec_end(&mut self) {
        // Port of erts/emulator/beam/erl_proc_sig_queue.h:2384 (erts_msgq_set_save_next),
        // OTP-29.1.1.
        self.inbox.set_save_next();
        self.pass_markers_at_save();
    }

    /// Removes the first message of a plain receive: no queued priority range, receive marker,
    /// memory breakpoint or seq_trace token. Priority items alone do not exclude this path.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1167 (beam_jit_remove_message:
    // erts_msgq_unlink_msg_set_save_first) and erl_proc_sig_queue.h:2366, OTP-29.1.1.
    #[inline]
    pub(crate) fn remove_first_message(&mut self) -> Result<bool, VmError> {
        if !self.inbox.entries.save_is_first()
            || *self.inbox.flags_mut() & FS_PRIO_MQ_END_MARK != 0
            || self.receive_marker_block.is_some()
            || crate::proc_create::raw::erts_psd_get::<Vec<crate::trace_bp::ProcBpTrace>>(
                &self.psd,
                crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP,
            )
            .is_some_and(|entries| !entries.is_empty())
            || !self
                .inbox
                .pop_front_untokened(&mut self.heap, self.seq_trace_token.is_some())?
        {
            return Ok(false);
        }
        self.set_delay_gc(false);
        crate::natives::erts_debug::after_message_queue_change(self);
        // erts_msgq_unlink_msg_set_save_first: SAVE_INFO_FIRST so a later
        // insert_prepared_prio_msg retargets save. A scheduled port-op reply
        // (erts_msgq_set_save_end) leaves LAST until this receive.
        self.msgq_set_save_first();
        self.cancel_receive_timer();
        Ok(true)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn remove_message(
        &mut self,
        ctx: Option<&mut arinsal_sched::RunCtx<'_, crate::Process>>,
    ) -> Result<(), VmError> {
        self.remove_message_inner(ctx)
    }

    fn remove_message_inner(
        &mut self,
        ctx: Option<&mut arinsal_sched::RunCtx<'_, crate::Process>>,
    ) -> Result<(), VmError> {
        // Port of erts/emulator/beam/erl_message.c:975 (erts_save_message_in_proc,
        // erts_adjust_message_break), OTP-29.1.1: a message that was copied onto the heap is
        // counted by call_memory when it is received.
        let call_memory_active = crate::proc_create::raw::erts_psd_get::<
            Vec<crate::trace_bp::ProcBpTrace>,
        >(
            &self.psd, crate::proc_create::raw::ERTS_PSD_CALL_MEMORY_BP
        )
        .is_some_and(|entries| !entries.is_empty());
        let on_heap_words = if call_memory_active && self.inbox.is_on_heap_at_save() {
            self.inbox
                .peek()
                .map_or(0, |term| arinsal_term::size_object(*term))
        } else {
            0
        };
        let removed_message = self.inbox.remove_to_heap_with_token(&mut self.heap)?;
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1168-1171 (beam_jit_remove_message:
        // erts_save_message_in_proc, then F_DELAY_GC cleared), OTP-29.1.1.
        self.set_delay_gc(false);
        if on_heap_words != 0 {
            crate::trace_bp::adjust_memory_break(self, on_heap_words as i64);
        }
        let (term, state) = removed_message
            .ok_or_else(|| VmError::Unsupported("remove_message without current message".into()))?;

        // Native code removes messages without the run context; the process knows its pid.
        if crate::seq_trace::needs_receive(&state, self)
            && let Some(pid) = ctx
                .as_deref()
                .map(|run_ctx| run_ctx.pid())
                .or(self.self_pid())
        {
            let message =
                arinsal_term::to_owned(term).unwrap_or(arinsal_etf::OwnedTerm::atom("undefined"));
            crate::seq_trace::on_receive(self, ctx, pid, state, message);
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.h:2367
        // (erts_msgq_unlink_msg_set_save_first), OTP-29.1.1.
        crate::natives::erts_debug::after_message_queue_change(self);
        self.msgq_set_save_first();
        self.cancel_receive_timer();
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn timeout(&mut self) {
        // `timeout` leaves the current receive and prepares the next one.
        // Port of erts/emulator/beam/emu/msg_instrs.tab (`timeout`) and
        // erl_proc_sig_queue.h:2331 (`erts_msgq_set_save_first`), OTP-29.1.1.
        self.msgq_set_save_first();
        self.cancel_receive_timer();
    }

    /// `CANCEL_TIMER(c_p)`: leaves the receive (F_INSLPQUEUE / F_TIMO cleared) and cancels a
    /// receive timer the scheduler set for it.
    // Port of erts/emulator/beam/erl_process.h:1841-1849 (CANCEL_TIMER) and
    // erl_hl_timer.c:2832-2846 (erts_cancel_proc_timer), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn cancel_receive_timer(&mut self) {
        self.receive_infinity = false;
        if self.receive_timeout_pos.take().is_some() {
            self.receive_timeout_next = 0;
            if let Some(probe) = self.signal_probe() {
                arinsal_sched::erts_cancel_proc_timer::<crate::Process>(probe.receive_timer());
            }
        }
    }

    /// `ERTS_PTMR_IS_TIMED_OUT(c_p)`.
    #[inline]
    pub(crate) fn receive_timer_timed_out(&self) -> bool {
        self.signal_probe()
            .is_some_and(|probe| probe.receive_timer().timed_out())
    }

    /// Schedule-in of a process whose receive timer fired: it continues at the `timeout`
    /// instruction of its receive (`p->i = def_arg_reg[0]`), whatever it was doing in the
    /// receive loop, and the timer word is cleared.
    // Port of erts/emulator/beam/erl_process.c:10451-10459 (erts_schedule), OTP-29.1.1.
    pub(crate) fn receive_timeout_schedule_in(&mut self) {
        let next = self.receive_timeout_next;
        let Some(probe) = self.signal_probe() else {
            return;
        };
        if next == 0
            || probe.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::EXITING != 0
            || !probe.receive_timer().timed_out()
        {
            return;
        }
        // ERTS_PTMR_CLEAR; F_INSLPQUEUE becomes F_TIMO (`receive_timeout_pos` stays set until
        // `timeout` runs).
        probe.receive_timer().clear();
        #[cfg(target_arch = "aarch64")]
        self.set_native_pc(Some(next));
        #[cfg(target_arch = "x86_64")]
        {
            self.heap.abi.i = next as *const _;
        }
    }

    /// `i_wait_timeout`: sets the receive timer once per receive. `Some(0)` takes the
    /// timeout now, `Some(pos)` waits with the timer at wheel position `pos` (see
    /// [`arinsal_sched::erts_set_proc_timer_term`]), `None` waits without a timer.
    pub(crate) fn wait_timeout(&mut self, value: Term) -> Result<Option<u64>, VmError> {
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1208-1240
        // (beam_jit_wait_timeout), OTP-29.1.1: the receive helper clears F_DELAY_GC before
        // jumping here; with F_INSLPQUEUE or F_TIMO set the timer is already set and the
        // operand is not read again (no X register is live across the wait).
        if let Some(pos) = self.receive_timeout_pos {
            // No clock is read: the timer word says whether the timer fired
            // (ERTS_PTMR_IS_TIMED_OUT, which beam_jit_wait_locked tests), and a timer that has
            // not fired stays set.
            return Ok(Some(if self.receive_timer_timed_out() {
                0
            } else {
                pos
            }));
        }
        if self.receive_infinity {
            return Ok(None);
        }
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1216-1218: with no timer set,
        // literal zero selects RET_next without consulting time.
        if value.as_small() == Some(0) {
            return Ok(Some(0));
        }
        if value.as_atom() == Some(arinsal_term::atoms::INFINITY) {
            self.receive_infinity = true;
            return Ok(None);
        }
        let timeout_value = || {
            VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                arinsal_term::atoms::TIMEOUT_VALUE,
            )))
        };
        // Port of erts/emulator/beam/erl_hl_timer.c:2786-2806 (erts_set_proc_timer_term:
        // negative, non-integer and > 2^32-1 values are rejected) and msg_instrs.tab:342-345
        // (an invalid timer resets the save pointer), OTP-29.1.1.
        let ms = match value.as_small() {
            Some(ms) if (0..=i64::from(u32::MAX)).contains(&ms) => ms as u64,
            _ => {
                self.timeout();
                return Err(timeout_value());
            }
        };
        // Port of erts/emulator/beam/erl_hl_timer.c:2786-2806 (erts_set_proc_timer_term),
        // OTP-29.1.1: one monotonic clock read gives the wheel position the timer keeps.
        let pos = arinsal_sched::receive_timeout_pos(ms);
        self.receive_timeout_pos = Some(pos);
        Ok(Some(pos))
    }
}

/// Reserves a receive marker (`recv_marker_reserve`).
// Port of erts/emulator/beam/erl_proc_sig_queue.h:2226 (erts_msgq_recv_marker_insert),
// OTP-29.1.1: the outer queue is fetched (`erts_proc_sig_fetch`) before the marker is
// inserted, with the scheduler data the process reaches through `c_p`.
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_insert(header: *mut arinsal_beamasm::ProcessHeader) -> u64 {
    let Some(process) = crate::native_hooks::enter_runtime(header) else {
        return 0;
    };
    let fetched = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            if process.signal_probe().is_none() {
                process.set_signal_probe(ctx.signal_probe());
            }
            process.fetch_signals(ctx)
        })
    })
    .flatten()
    .expect("native code runs inside an executor slice, which publishes its scheduler data");
    match fetched.and_then(|()| process.reserve_receive_marker()) {
        Ok(marker) => crate::native_hooks::raw(marker),
        Err(_) => {
            crate::native_hooks::set_error(process, "system_limit");
            0
        }
    }
}

/// Binds a receive marker to a reference (`recv_marker_bind`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_bind(
    header: *mut arinsal_beamasm::ProcessHeader,
    marker: u64,
    reference: u64,
) {
    if let Some(process) = crate::native_hooks::enter_runtime(header) {
        process.bind_receive_marker(
            crate::native_hooks::from_raw(marker),
            crate::native_hooks::from_raw(reference),
        );
    }
}

/// Clears the marker of a reference (`recv_marker_clear`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_clear(
    header: *mut arinsal_beamasm::ProcessHeader,
    reference: u64,
) {
    if let Some(process) = crate::native_hooks::enter_runtime(header) {
        process.clear_receive_marker(crate::native_hooks::from_raw(reference));
    }
}

/// Moves the save pointer to the marker of a reference (`recv_marker_use`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_recv_marker_set_save(
    header: *mut arinsal_beamasm::ProcessHeader,
    reference: u64,
) {
    if let Some(process) = crate::native_hooks::enter_runtime(header) {
        process.use_receive_marker(crate::native_hooks::from_raw(reference));
    }
}

/// `erts_proc_sig_receive_helper`, called by `i_loop_rec_shared` when the message queue is
/// exhausted at the save pointer: fetch the outer queue and handle signals until a message is
/// available, the queues are empty, or the reductions run out. The message node goes to
/// `*msgpp`, `get_out` to `*get_outp`; returns the reductions consumed.
// Port of erts/emulator/beam/erl_proc_sig_queue.c:7730-7880 (erts_proc_sig_receive_helper)
// and erts/emulator/beam/jit/arm/instr_msg.cpp (emit_i_loop_rec_shared), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_proc_sig_receive_helper(
    header: *mut arinsal_beamasm::ProcessHeader,
    fcalls: i32,
    neg_o_reds: i32,
    msgpp: *mut u64,
    get_outp: *mut i32,
) -> i32 {
    let Some(process) = crate::native_hooks::enter_runtime(header) else {
        return 0;
    };
    let result = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        arinsal_sched::RunCtx::with_current(esdp, |ctx| {
            if process.signal_probe().is_none() {
                process.set_signal_probe(ctx.signal_probe());
            }
            process.receive_helper(ctx, fcalls - neg_o_reds)
        })
    })
    .flatten()
    .expect("native code runs inside an executor slice, which publishes its scheduler data");
    let (consumed, message, get_out) = match result {
        (consumed, crate::process::ReceiveHelper::Message) => (
            consumed,
            process
                .inbox
                .entries
                .peek_node()
                .map_or(0, |node| node.as_ptr() as u64),
            0,
        ),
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

/// Advances the save pointer (`loop_rec_end`).
#[unsafe(no_mangle)]
pub extern "C" fn erts_msgq_set_save_next(header: *mut arinsal_beamasm::ProcessHeader) {
    if let Some(process) = crate::native_hooks::enter_runtime(header) {
        process.loop_rec_end();
    }
}

#[cfg(test)]
mod tests {
    use super::{MARKER_SLOTS, Process, Term};
    use num_traits::ToPrimitive;

    #[test]
    fn marker_block_is_allocated_only_for_a_nonempty_mailbox() {
        let mut process = Process::new();
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        assert_eq!(
            process.reserve_receive_marker().unwrap(),
            Term::atom(arinsal_term::atoms::UNDEFINED)
        );
        assert!(process.cold.is_none());
        assert_eq!(process.heap.abi.sig_qs.recv_mrk_blk, 0);
        process.inbox.push_back(Term::small(7).unwrap());
        let first = process.reserve_receive_marker().unwrap();
        assert_eq!(first, Term::small(arinsal_term::MIN_SMALL).unwrap());
        let block = process.receive_marker_block.as_deref().unwrap();
        assert_eq!(
            process.heap.abi.sig_qs.recv_mrk_blk,
            std::ptr::from_ref(block) as usize
        );
        process.remove_message(None).unwrap();
        assert!(process.receive_marker_block.is_none());
        assert_eq!(process.heap.abi.sig_qs.recv_mrk_blk, 0);
        process.inbox.push_back(Term::small(8).unwrap());
        assert_ne!(first, process.reserve_receive_marker().unwrap());
    }

    #[test]
    fn marker_ids_continue_as_bignums_past_the_small_range() {
        let mut process = Process::new();
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        process.inbox.push_back(Term::small(7).unwrap());
        process.uniq_counter = arinsal_term::MAX_SMALL - arinsal_term::MIN_SMALL + 1;
        let marker = process.reserve_receive_marker().unwrap();
        assert_eq!(marker.as_small(), None);
        assert_eq!(
            arinsal_term::raw::big_value(marker).and_then(|value| value.to_i64()),
            Some(arinsal_term::MAX_SMALL + 1)
        );
        assert_eq!(
            process.uniq_counter,
            arinsal_term::MAX_SMALL - arinsal_term::MIN_SMALL + 2
        );
    }

    #[test]
    fn marker_count_stays_bounded_through_100k_call_cycles() {
        let mut process = Process::new();
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        for i in 0..100_000 {
            process.inbox.push_back(Term::small(i).unwrap());
            let marker = process.reserve_receive_marker().unwrap();
            // Bound to a non-reference: the marker is unused and reused first.
            process.bind_receive_marker(marker, Term::atom(arinsal_term::atoms::UNDEFINED));
            let live = process
                .receive_marker_block
                .as_ref()
                .map_or(0, |markers| markers.len());
            assert!(live <= MARKER_SLOTS);
            process.remove_message(None).unwrap();
        }
        // The leading markers went with the last message.
        assert!(process.receive_marker_block.is_none());
        assert_eq!(process.heap.abi.sig_qs.recv_mrk_blk, 0);
        assert!(process.inbox.is_empty());
    }

    #[test]
    fn prio_exit_is_received_before_an_ordinary_message_already_in_the_queue() {
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:4745-4749 (handle_exit_signal:
        // insert_prepared_prio_msg) and :2331 (erts_msgq_set_save_first after unlink): a
        // priority EXIT is at save ahead of an ordinary message already in the inner queue;
        // after it is received, save is the ordinary message, not a prio-queue marker.
        let mut process = Process::new();
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        let first = Term::small(1).unwrap();
        let exit = Term::small(2).unwrap();
        process.inbox.push_back(first);
        process.prio_item_added(super::PrioItemType::Link);
        process.push_priority_message(exit).unwrap();
        process.prio_item_deleted(super::PrioItemType::Link);
        assert_eq!(process.inbox.peek().copied(), Some(exit));
        process.remove_message(None).unwrap();
        assert_eq!(process.inbox.peek().copied(), Some(first));
        process.remove_message(None).unwrap();
        assert!(process.inbox.peek().is_none());
    }

    #[test]
    fn remove_first_message_clears_save_end_so_a_prio_exit_is_at_save() {
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:1167
        // (erts_msgq_unlink_msg_set_save_first) and erl_proc_sig_queue.h:2366, OTP-29.1.1:
        // a scheduled port-op reply sets SAVE_INFO_LAST; receiving it must restore FIRST
        // so insert_prepared_prio_msg retargets save ahead of an ordinary message.
        let mut process = Process::new();
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        let reply = Term::small(0).unwrap();
        let first = Term::small(1).unwrap();
        let exit = Term::small(2).unwrap();
        process.msgq_set_save_end();
        process.inbox.push_back(reply);
        assert!(process.remove_first_message().unwrap());
        process.inbox.push_back(first);
        process.prio_item_added(super::PrioItemType::Link);
        process.push_priority_message(exit).unwrap();
        process.prio_item_deleted(super::PrioItemType::Link);
        assert_eq!(process.inbox.peek().copied(), Some(exit));
        process.remove_message(None).unwrap();
        assert_eq!(process.inbox.peek().copied(), Some(first));
        process.remove_message(None).unwrap();
        assert!(process.inbox.peek().is_none());
    }
}
