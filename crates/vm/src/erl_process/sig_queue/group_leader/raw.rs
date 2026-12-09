//! Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsSigGroupLeader), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::message::{NODE_HEADER_BYTES, SignalHost, sigtag};
use arinsal_term::raw::BlockHeap;
use arinsal_term::{ErlOffHeap, Term, copy_struct, size_object};
use std::mem::{ManuallyDrop, MaybeUninit, size_of};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

const ACTIVE: usize = 1;
const RECEIVER: usize = 2;
const SENDER: usize = 4;

#[repr(C)]
struct ErtsSigGroupLeader {
    common: [usize; NODE_HEADER_BYTES / size_of::<usize>()],
    flags: AtomicUsize,
    group_leader: Term,
    reply_to: Term,
    reference: Term,
    off_heap: ErlOffHeap,
}

/// `group_leader`, `reference` and `off_heap.first` of the queued signal at `header`.
///
/// Contract: `header` is a queued group-leader signal, not taken out while the call runs.
fn read_queued(header: NonNull<u8>) -> (Term, Term, usize) {
    // SAFETY: the contract; both terms and the off-heap list are written before the signal is
    // queued and stay unchanged while it is.
    unsafe {
        let sgl = header.cast::<ErtsSigGroupLeader>().as_ptr();
        ((*sgl).group_leader, (*sgl).reference, (*sgl).off_heap.first)
    }
}

const HEADER_WORDS: usize = size_of::<ErtsSigGroupLeader>() / size_of::<u64>();

/// Sender's ownership of the signal until its priority check has completed.
pub struct GroupLeaderSender(NonNull<ErtsSigGroupLeader>);

/// Receiver's ownership of the group leader signal after it leaves the queue.
#[derive(Debug, Eq, PartialEq)]
pub struct GroupLeaderRequest(NonNull<ErtsSigGroupLeader>);

// SAFETY: the receiver owns its flag and the signal terms are immutable after publication.
unsafe impl Send for GroupLeaderRequest {}

/// Allocate the signal and copy both terms into the trailing heap of its queue node.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_group_leader).
pub fn erts_sig_group_leader<S: SignalHost>(
    group_leader: Term,
    reply_to: Term,
    reference: Term,
) -> (crate::OwnedSignal<S>, Option<GroupLeaderSender>) {
    let leader_words = size_object(group_leader);
    let ref_words = size_object(reference);
    let words = HEADER_WORDS + leader_words + ref_words;
    let bytes = words * size_of::<u64>();
    let block = erts_alloc_fnf(ErtsAlcType::SIG_DATA, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SIG_DATA, bytes));
    let ptr = block.cast::<ErtsSigGroupLeader>();
    let sender = (reply_to != Term::NIL).then(|| GroupLeaderSender(ptr));
    let flags = ACTIVE | RECEIVER | if sender.is_some() { SENDER } else { 0 };
    // SAFETY: the signal allocation has an aligned header and exactly the reserved heap words.
    unsafe {
        let trailing = std::slice::from_raw_parts_mut(
            ptr.as_ptr().add(1).cast::<MaybeUninit<u64>>(),
            leader_words + ref_words,
        );
        let mut heap = BlockHeap::over_uninit(trailing);
        let group_leader = copy_struct(group_leader, &mut heap, leader_words);
        let reference = copy_struct(reference, &mut heap, ref_words);
        ptr.as_ptr().write(ErtsSigGroupLeader {
            common: [0; NODE_HEADER_BYTES / size_of::<usize>()],
            flags: AtomicUsize::new(flags),
            group_leader,
            reply_to,
            reference,
            off_heap: ErlOffHeap {
                first: heap.into_off_heap(),
                overhead: 0,
            },
        });
    }
    let tag = sigtag::make_tag(sigtag::OP_GROUP_LEADER, sigtag::TYPE_UNDEFINED, 0);
    (crate::OwnedSignal::host_node(block, tag), sender)
}

impl GroupLeaderSender {
    /// Cancel a still-active signal when the recipient terminated during priority elevation.
    /// Return whether the sender must answer on behalf of the recipient.
    pub fn finish(self, recipient_found: bool) -> bool {
        let this = ManuallyDrop::new(self);
        let clear = SENDER | if recipient_found { 0 } else { ACTIVE };
        let flags = release(this.0, SENDER, clear);
        !recipient_found && flags & ACTIVE != 0
    }
}

impl Drop for GroupLeaderSender {
    fn drop(&mut self) {
        release(self.0, SENDER, SENDER);
    }
}

impl GroupLeaderRequest {
    /// Transfer the receiver's ownership from the group leader queue node.
    ///
    /// # Safety
    /// `header` must be the group leader signal removed from its queue, taken once.
    pub unsafe fn take_host(header: NonNull<u8>) -> Self {
        Self(header.cast())
    }

    /// `(size_object(group_leader) + size_object(ref)) * sizeof(Eterm) +
    /// sizeof(ErtsSigGroupLeader) - sizeof(Eterm)` of the signal at `header`.
    ///
    /// Contract: `header` is a queued group-leader signal, not taken out while the call runs.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_signal_size,
    // ERTS_SIG_Q_OP_GROUP_LEADER), OTP-29.1.1.
    pub fn signal_size(header: NonNull<u8>) -> usize {
        let (group_leader, reference, _) = read_queued(header);
        let words = arinsal_term::size_object(group_leader) + arinsal_term::size_object(reference);
        words * size_of::<Term>() + size_of::<ErtsSigGroupLeader>() - size_of::<Term>()
    }

    /// `sgl->oh.first` of the signal at `header`.
    ///
    /// Contract: `header` is a queued group-leader signal, not taken out while the call runs.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig,
    // ERTS_SIG_Q_OP_GROUP_LEADER), OTP-29.1.1.
    pub fn off_heap_first(header: NonNull<u8>) -> usize {
        read_queued(header).2
    }

    /// The signal header this request owns.
    pub fn header(&self) -> NonNull<u8> {
        self.0.cast()
    }

    /// Claim ACTIVE and handle the copied terms while the signal owns their heap.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_group_leader).
    pub fn handle(&self, handle: impl FnOnce(Term, Term, Term)) {
        if reset_flags(self.0, ACTIVE) & ACTIVE != 0 {
            // SAFETY: RECEIVER keeps the allocation live. Only the atomic flags can change.
            unsafe {
                let sig = self.0.as_ptr();
                handle((*sig).group_leader, (*sig).reply_to, (*sig).reference);
            }
        }
    }
}

impl Drop for GroupLeaderRequest {
    fn drop(&mut self) {
        release(self.0, RECEIVER, RECEIVER);
    }
}

fn reset_flags(ptr: NonNull<ErtsSigGroupLeader>, flags: usize) -> usize {
    // SAFETY: the caller holds its sender or receiver ownership bit until the atomic update.
    unsafe { (*ptr.as_ptr()).flags.fetch_and(!flags, Ordering::AcqRel) }
}

fn release(ptr: NonNull<ErtsSigGroupLeader>, owner: usize, clear: usize) -> usize {
    let flags = reset_flags(ptr, clear);
    if flags & ((SENDER | RECEIVER) & !owner) == 0 {
        // SAFETY: the last owner releases the copied terms and gives the original block back.
        unsafe {
            let sig = ptr.as_ptr();
            arinsal_term::raw::cleanup_off_heap((*sig).off_heap.first);
        }
        erts_free(ErtsAlcType::SIG_DATA, ptr.cast());
    }
    flags
}
