//! Port of erts/emulator/beam/dist.c (dist_seq_rbt_* and sequence cleanup), OTP-29.1.1.
//! See erts/emulator/beam/dist.h (DistSeqNode) for the inline heap-fragment layout.

use super::{
    DistInput, ErtsConMonLnkSeqCleanup, ErtsDistExternal, ErtsDistExternalData, VmError, badarg,
};
use crate::erl_rbtree::raw::{Links, Rbt, YieldState};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::message::{
    HFRAG_MEM_OFFSET, NodeFragment, from_message_buffer, into_message_buffer,
};
use std::mem::{ManuallyDrop, align_of, offset_of, size_of};
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};

/// `ErlHeapFragment.mem[0]` precedes the intrusive links in the C struct. On completion the
/// control tuple again uses the entire word area, including these links.
#[repr(C)]
struct DistSeqNode {
    hfrag: [u64; HFRAG_MEM_OFFSET / size_of::<u64>() + 1],
    links: Links<Self, libc::c_char>,
    seq_id: u64,
    cnt: i32,
    ctl_len: usize,
}

type NodePtr = *mut DistSeqNode;
type DistSeqRbt = Rbt<DistSeqNode, libc::c_char, { offset_of!(DistSeqNode, links) }>;

const NODE_WORDS: usize = (size_of::<DistSeqNode>() - HFRAG_MEM_OFFSET) / size_of::<u64>();
const EXT_WORDS: usize = size_of::<ExternalHeader>().div_ceil(size_of::<u64>());
const _: () = assert!(align_of::<ExternalHeader>() <= align_of::<u64>());
const _: () = assert!(align_of::<ErtsDistExternalData>() <= align_of::<u64>());

/// The continuation entries of `ErtsDistExternal.data`, reserved after its header.
/// Only the received entries own binaries.
struct DistFragments {
    data: NonNull<Option<ErtsDistExternalData>>,
    count: usize,
}

impl DistFragments {
    // Port of erts/emulator/beam/external.c (erts_dist_ext_frag), OTP-29.1.1.
    fn set(&mut self, frag_id: u64, mut data: ErtsDistExternalData) -> Result<(), VmError> {
        let index = usize::try_from(frag_id)
            .ok()
            .and_then(|id| self.count.checked_sub(id))
            .filter(|&index| index < self.count)
            .ok_or_else(badarg)?;
        data.retain_binary();
        // SAFETY: this is an initialized slot in the unique fragment tail.
        unsafe { *self.data.as_ptr().add(index) = Some(data) };
        Ok(())
    }

    fn clear(&mut self) {
        let count = std::mem::take(&mut self.count);
        // SAFETY: all count entries in the unique tail were initialized before publication.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.data.as_ptr(), count));
        }
    }
}

impl Deref for DistFragments {
    type Target = [Option<ErtsDistExternalData>];

    fn deref(&self) -> &Self::Target {
        // SAFETY: all entries are initialized, and the owner keeps them live.
        unsafe { std::slice::from_raw_parts(self.data.as_ptr(), self.count) }
    }
}

impl Drop for DistFragments {
    fn drop(&mut self) {
        self.clear();
    }
}

struct ExternalHeader {
    edep: ErtsDistExternal,
    fragments: DistFragments,
}

/// A heap fragment with an initialized trailing `ErtsDistExternal`.
pub(crate) struct DistExtFragment {
    fragment: ManuallyDrop<NodeFragment>,
    edep: NonNull<ExternalHeader>,
}

// SAFETY: both the heap fragment and its trailing descriptor have a single owner.
unsafe impl Send for DistExtFragment {}

// Port of erts/emulator/beam/external.c (erts_dist_ext_size), OTP-29.1.1.
fn ext_words(continuations: usize) -> Option<usize> {
    continuations
        .checked_mul(size_of::<Option<ErtsDistExternalData>>())
        .map(|size| size.div_ceil(size_of::<u64>()))
        .and_then(|words| words.checked_add(EXT_WORDS))
}

// Port of erts/emulator/beam/external.c (erts_make_dist_ext_copy), OTP-29.1.1.
fn place_dist_ext(
    destination: NonNull<ExternalHeader>,
    continuations: usize,
    edep: ErtsDistExternal,
) {
    let tail = destination
        .as_ptr()
        .wrapping_byte_add(EXT_WORDS * size_of::<u64>())
        .cast::<Option<ErtsDistExternalData>>();
    // SAFETY: the destination is the aligned, uninitialized start of the external area,
    // within the owning HEAP_FRAG and followed by the reserved continuation slots.
    unsafe {
        for index in 0..continuations {
            tail.add(index).write(None);
        }
        destination.as_ptr().write(ExternalHeader {
            edep,
            fragments: DistFragments {
                data: NonNull::new_unchecked(tail),
                count: continuations,
            },
        });
    }
}

impl DistExtFragment {
    /// Keep a copied external descriptor in a message heap buffer.
    // Port of erts/emulator/beam/erl_message.c (erts_queue_dist_message), OTP-29.1.1.
    pub(crate) fn new(edep: ErtsDistExternal) -> Self {
        let fragment = NodeFragment::new_message_buffer(EXT_WORDS);
        let edep_ptr = NonNull::new(fragment.head_bounds().0.cast()).expect("message buffer");
        place_dist_ext(edep_ptr, 0, edep);
        Self {
            fragment: ManuallyDrop::new(fragment),
            edep: edep_ptr,
        }
    }

    /// Decode control in the former node area, then cover unused words with a heap filler.
    // Port of erts/emulator/beam/dist.c (erts_net_message, control decode and filler), OTP-29.1.1.
    pub(crate) fn decode_control(&mut self, ctl_len: usize) -> Option<arinsal_term::Term> {
        let used = ctl_len.max(NODE_WORDS);
        self.fragment.set_head_used(0);
        let mut target = self.fragment.fragment_mut();
        // SAFETY: this method limits heap writes to the reserved control area, before edep.
        let edep = unsafe { &mut self.edep.as_mut().edep };
        let control = {
            let mut factory = arinsal_term::HeapReservation::new(&mut target, ctl_len);
            crate::natives::external_dist::erts_decode_dist_ext(None, &mut factory, edep, false)?
        };
        self.fragment.write_heap_filler(used);
        Some(control)
    }

    /// Join and release the stored input binaries at the receiver's payload size pass.
    // Port of erts/emulator/beam/external.c (erts_decode_dist_ext_size, payload), OTP-29.1.1.
    pub(crate) fn join_payload_fragments(&mut self) {
        // SAFETY: the owner keeps the initialized external header and its tail live and unique.
        let header = unsafe { self.edep.as_mut() };
        header.edep.join_payload_fragments(&header.fragments);
        header.fragments.clear();
    }

    /// Words of decoded control retained by this fragment.
    pub(crate) fn heap_words(&self) -> usize {
        self.fragment.len()
    }

    /// Release the external copy and give its control heap to the decoded message.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
    pub(crate) fn into_control_fragment(self) -> NodeFragment {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: this owner is suppressed, so release the descriptor before moving its buffer.
        unsafe {
            this.edep.as_ptr().drop_in_place();
            ManuallyDrop::take(&mut this.fragment)
        }
    }
}

impl Deref for DistExtFragment {
    type Target = ErtsDistExternal;

    fn deref(&self) -> &Self::Target {
        // SAFETY: the live buffer owns this initialized descriptor.
        unsafe { &self.edep.as_ref().edep }
    }
}

impl DerefMut for DistExtFragment {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: the exclusive buffer owner also owns the descriptor exclusively.
        unsafe { &mut self.edep.as_mut().edep }
    }
}

impl Drop for DistExtFragment {
    fn drop(&mut self) {
        // SAFETY: drop the initialized descriptor exactly once, before releasing its storage.
        unsafe {
            self.edep.as_ptr().drop_in_place();
            ManuallyDrop::drop(&mut self.fragment);
        }
    }
}

/// `dep->sequences`, mutated by the controller under the dist entry lock.
#[derive(Default)]
pub(crate) struct DistSeqTree(DistSeqRbt);

// SAFETY: all nodes belong to the exclusively borrowed tree; the entry lock protects it
// until its root is handed off to the scheduler's connection cleanup.
unsafe impl Send for DistSeqTree {}

impl std::fmt::Debug for DistSeqTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DistSeqTree").field(&self.0.root).finish()
    }
}

impl DistSeqTree {
    /// Insert the first fragment and complete it immediately if it is also the last.
    // Port of erts/emulator/beam/dist.c (erts_net_message, ERTS_PREP_DIST_EXT_FRAG), OTP-29.1.1.
    pub(crate) fn start(
        &mut self,
        seq_id: u64,
        frag_id: u64,
        ctl_len: usize,
        edep: ErtsDistExternal,
    ) -> Result<Option<DistInput>, VmError> {
        let used = ctl_len.max(NODE_WORDS);
        let continuations = usize::try_from(frag_id - 1).map_err(|_| badarg())?;
        let words = ext_words(continuations)
            .and_then(|extra| used.checked_add(extra))
            .ok_or_else(badarg)?;
        let mut hfrag = NodeFragment::new_message_buffer(words);
        hfrag.set_head_used(used);
        let node: NodePtr = into_message_buffer(hfrag).as_ptr().cast();
        // SAFETY: the freshly allocated HEAP_FRAG covers the node prefix and the external
        // descriptor. Write only the fields beyond the allocator's initialized header.
        let duplicate = unsafe {
            ptr::addr_of_mut!((*node).seq_id).write(seq_id);
            ptr::addr_of_mut!((*node).cnt).write(frag_id as i32);
            ptr::addr_of_mut!((*node).ctl_len).write(ctl_len);
            self.0.insert(node, true, |x| seq_id.cmp(&(*x).seq_id))
        };
        if !duplicate.is_null() {
            free_message_buffer(node);
            return Err(badarg());
        }
        place_dist_ext(ext(node), continuations, edep);
        // SAFETY: this controller is the sole writer under the entry lock and has initialized cnt.
        unsafe {
            if frag_id > 1 {
                (*node).cnt = (*node).cnt.wrapping_sub(1);
                return Ok(None);
            }
        }
        self.finish_fragment(seq_id, frag_id, None)
    }

    /// Find and append a continuation by sequence id, deleting the tree node on completion.
    // Port of erts/emulator/beam/dist.c (erts_net_message, ERTS_PREP_DIST_EXT_FRAG_CONT),
    // OTP-29.1.1.
    pub(crate) fn finish_fragment(
        &mut self,
        seq_id: u64,
        frag_id: u64,
        data: Option<ErtsDistExternalData>,
    ) -> Result<Option<DistInput>, VmError> {
        // SAFETY: the entry lock keeps every linked, initialized node live.
        let node = unsafe { self.0.lookup(|x| seq_id.cmp(&(*x).seq_id)) };
        if node.is_null() {
            return Err(badarg());
        }
        // SAFETY: lookup found a live node, and the entry lock grants exclusive access.
        unsafe {
            if let Some(data) = data {
                (*ext(node).as_ptr()).fragments.set(frag_id, data)?;
            }
            if (*node).cnt as u64 != frag_id {
                return Err(badarg());
            }
            (*node).cnt = (*node).cnt.wrapping_sub(1);
            if frag_id > 1 {
                return Ok(None);
            }
            self.0.delete(node);
            let ctl_len = (*node).ctl_len;
            Ok(Some(DistInput::Fragmented {
                ctl_len,
                external: DistExtFragment {
                    edep: ext(node),
                    fragment: ManuallyDrop::new(from_message_buffer(NonNull::new_unchecked(
                        node.cast(),
                    ))),
                },
            }))
        }
    }
}

impl Drop for DistSeqTree {
    fn drop(&mut self) {
        // SAFETY: this owner still has exclusive access to an intact tree.
        unsafe {
            self.0.foreach_destroy_yielding(
                &mut YieldState::default(),
                isize::MAX,
                dist_seq_cleanup,
            )
        };
    }
}

// Port of erts/emulator/beam/external.h (erts_get_dist_ext), OTP-29.1.1.
fn ext(node: NodePtr) -> NonNull<ExternalHeader> {
    // SAFETY: the sequence node's ctl_len is initialized at allocation, and its HEAP_FRAG
    // reserves the aligned descriptor immediately after the larger of the node and control.
    let used = unsafe { (*node).ctl_len }.max(NODE_WORDS);
    let pointer = node
        .wrapping_byte_add(HFRAG_MEM_OFFSET + used * size_of::<u64>())
        .cast();
    NonNull::new(pointer).expect("message buffer")
}

fn free_message_buffer(node: NodePtr) {
    // SAFETY: the caller transferred ownership from a detached HEAP_FRAG whose descriptor
    // either has been released or was never initialized.
    drop(unsafe { from_message_buffer(NonNull::new_unchecked(node.cast())) });
}

// Port of erts/emulator/beam/dist.c (dist_seq_cleanup), OTP-29.1.1.
fn dist_seq_cleanup(node: NodePtr) -> isize {
    // SAFETY: the detached tree owns the external payload in this live sequence's tail.
    unsafe { ext(node).as_ptr().drop_in_place() };
    free_message_buffer(node);
    1
}

/// `DistSeqNodeYieldState`: private root and restart position after a cleanup slice.
#[derive(Default)]
struct DistSeqNodeYieldState {
    root: DistSeqRbt,
    rbt_ystate: YieldState<DistSeqNode>,
}

/// The allocated continuation of `erts_dist_seq_tree_foreach_delete_yielding`.
pub(super) struct SeqYieldState(AllocBlock);

// SAFETY: the cursor owns the detached tree and travels between callbacks on one scheduler.
unsafe impl Send for SeqYieldState {}

impl SeqYieldState {
    fn new(state: DistSeqNodeYieldState) -> Self {
        let mut block = AllocBlock::new(
            ErtsAlcType::SEQ_YIELD_STATE,
            size_of::<DistSeqNodeYieldState>().div_ceil(size_of::<u64>()),
        )
        .expect("erts_alloc ERTS_ALC_T_SEQ_YIELD_STATE");
        // SAFETY: this block is exclusively owned, word-aligned, and large enough for the state.
        unsafe {
            block
                .as_mut_ptr()
                .cast::<DistSeqNodeYieldState>()
                .write(state)
        };
        Self(block)
    }

    fn state_mut(&mut self) -> &mut DistSeqNodeYieldState {
        // SAFETY: the typed state was initialized at allocation and this borrow is exclusive.
        unsafe { &mut *self.0.as_mut_ptr().cast::<DistSeqNodeYieldState>() }
    }
}

impl Drop for SeqYieldState {
    fn drop(&mut self) {
        let state = self.state_mut();
        // SAFETY: the continuation owns the detached, possibly partially destroyed tree.
        unsafe {
            state
                .root
                .foreach_destroy_yielding(&mut state.rbt_ystate, isize::MAX, dist_seq_cleanup)
        };
    }
}

/// Transfer the root on the first slice, retaining a typed restart cursor only after yielding.
// Port of erts/emulator/beam/dist.c (erts_dist_seq_tree_foreach_delete_yielding), OTP-29.1.1.
pub(super) fn erts_dist_seq_tree_foreach_delete_yielding(
    tree: &mut DistSeqTree,
    yield_state: &mut Option<SeqYieldState>,
    reds: isize,
) -> isize {
    let mut first = DistSeqNodeYieldState::default();
    let state = match yield_state {
        Some(state) => state.state_mut(),
        None => {
            first.root = std::mem::take(&mut tree.0);
            &mut first
        }
    };
    // SAFETY: the live tree was detached, and only this continuation reads or frees its nodes.
    let remaining = unsafe {
        state
            .root
            .foreach_destroy_yielding(&mut state.rbt_ystate, reds, dist_seq_cleanup)
    };
    if remaining > 0 {
        *yield_state = None;
    } else if yield_state.is_none() {
        *yield_state = Some(SeqYieldState::new(first));
    }
    remaining
}

/// Owner of the `ERTS_ALC_T_CML_CLEANUP` argument to misc aux work.
pub(super) struct CmlCleanup(AllocBlock);

// SAFETY: the work queue transfers sole ownership, and every field of the argument is Send.
unsafe impl Send for CmlCleanup {}

impl CmlCleanup {
    pub(super) fn new(state: ErtsConMonLnkSeqCleanup) -> Self {
        fn assert_send<T: Send>() {}
        assert_send::<ErtsConMonLnkSeqCleanup>();
        let mut block = AllocBlock::new(
            ErtsAlcType::CML_CLEANUP,
            size_of::<ErtsConMonLnkSeqCleanup>().div_ceil(size_of::<u64>()),
        )
        .expect("erts_alloc ERTS_ALC_T_CML_CLEANUP");
        // SAFETY: the typed allocation is word-aligned, sized for the state and unique.
        unsafe {
            block
                .as_mut_ptr()
                .cast::<ErtsConMonLnkSeqCleanup>()
                .write(state)
        };
        Self(block)
    }

    pub(super) fn state_mut(&mut self) -> &mut ErtsConMonLnkSeqCleanup {
        // SAFETY: the state was initialized at allocation and this borrow is exclusive.
        unsafe { &mut *self.0.as_mut_ptr().cast::<ErtsConMonLnkSeqCleanup>() }
    }
}

impl Drop for CmlCleanup {
    fn drop(&mut self) {
        // SAFETY: the state is still live and will be destroyed only by this owner.
        unsafe { ptr::drop_in_place(self.state_mut()) };
    }
}
