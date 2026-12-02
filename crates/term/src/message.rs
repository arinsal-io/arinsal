//! Signal and message nodes: one allocation per queued signal, which for a message also holds
//! the heap fragment of its data.
//!
//! Port of erts/emulator/beam/erl_message.h/.c (`ErtsMessage` with `ErlHeapFragment hfrag`
//! inline, `erts_alloc_message`, `ERTS_MSG_COMBINED_HFRAG`, `erts_free_message`,
//! `erts_save_message_in_proc`, `erts_cleanup_messages`), OTP-29.1.1. The queue links (`next`)
//! are used by the scheduler's signal queues; this module owns the allocation and release of
//! nodes and of their inline fragments. All raw work on node memory is confined here.

use std::alloc::Layout;
use std::cell::Cell;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Arc;

mod raw;

pub use raw::{
    ErtsMessageRef, ExitSignalData, HFRAG_MEM_OFFSET, HeapFragmentTerm,
    cleanup_inline_message_fragment, from_message_buffer, init_inline_message_fragment,
    into_message_buffer,
};

use crate::bits::{RefcBinary, WritableBinary};
use crate::heap::{ErlOffHeap, HeapAlloc, link_magic_thing, link_node_thing, store};
pub use crate::raw::heap_frag::ErlHeapFragment as HeapFragment;
use crate::raw::heap_frag::{HeapFrag, MbufList};
use crate::{Node, Term};
use arinsal_alloc::typed::{ErtsAlcType, FixOrBox};
use std::num::NonZeroUsize;

/// The tag word of a signal node (`ErtsSignalCommon.tag`) and its parts.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.h (`ERTS_SIG_Q_OP_*`, `ERTS_SIG_Q_TYPE_*`,
/// `ERTS_PROC_SIG_MAKE_TAG`, `ERTS_PROC_SIG_OP`, `ERTS_PROC_SIG_TYPE`, `ERTS_PROC_SIG_XTRA`),
/// OTP-29.1.1. A signal's tag is a header word (`_TAG_HEADER_EXTERNAL_PID` with the op, type and
/// extra bits in its arity). An external message may carry `THE_NON_VALUE`, which is
/// a header word but has a different subtag.
pub mod sigtag {
    pub const OP_EXIT: u32 = 0;
    pub const OP_EXIT_LINKED: u32 = 1;
    pub const OP_MONITOR_DOWN: u32 = 2;
    pub const OP_MONITOR: u32 = 3;
    pub const OP_DEMONITOR: u32 = 4;
    pub const OP_LINK: u32 = 5;
    pub const OP_UNLINK: u32 = 6;
    pub const OP_GROUP_LEADER: u32 = 7;
    pub const OP_TRACE_CHANGE_STATE: u32 = 8;
    pub const OP_PERSISTENT_MON_MSG: u32 = 9;
    pub const OP_IS_ALIVE: u32 = 10;
    pub const OP_PROCESS_INFO: u32 = 11;
    pub const OP_SYNC_SUSPEND: u32 = 12;
    pub const OP_RPC: u32 = 13;
    pub const OP_DIST_SPAWN_REPLY: u32 = 14;
    pub const OP_ALTACT_MSG: u32 = 15;
    pub const OP_RECV_MARK: u32 = 16;
    pub const OP_UNLINK_ACK: u32 = 17;
    pub const OP_ADJ_MSGQ: u32 = 18;
    pub const OP_FLUSH: u32 = 19;
    pub const OP_NIF_SELECT: u32 = 20;

    /// `ERTS_MON_TYPE_PROC`.
    pub const TYPE_MON_PROC: u32 = 0;
    /// `ERTS_LNK_TYPE_PROC`.
    pub const TYPE_LNK_PROC: u32 = 10;
    /// `ERTS_LNK_TYPE_PORT`.
    pub const TYPE_LNK_PORT: u32 = 11;
    /// `ERTS_LNK_TYPE_DIST_PROC`.
    pub const TYPE_LNK_DIST_PROC: u32 = 12;
    /// `ERTS_MON_TYPE_SUSPEND`.
    pub const TYPE_MON_SUSPEND: u32 = 8;
    /// `ERTS_MON_TYPE_ALIAS`.
    pub const TYPE_MON_ALIAS: u32 = 9;
    /// `ERTS_SIG_Q_TYPE_UNDEFINED` (`ERTS_MON_LNK_TYPE_MAX + 1`).
    pub const TYPE_UNDEFINED: u32 = 14;
    /// `ERTS_SIG_Q_TYPE_DIST_LINK`.
    pub const TYPE_DIST_LINK: u32 = 15;
    /// `ERTS_SIG_Q_TYPE_GEN_EXIT`.
    pub const TYPE_GEN_EXIT: u32 = 16;
    /// `ERTS_SIG_Q_TYPE_DIST_PROC_DEMONITOR`.
    pub const TYPE_DIST_PROC_DEMONITOR: u32 = 17;
    /// `ERTS_SIG_Q_TYPE_HEAP` (`ERTS_MON_LNK_TYPE_MAX + 8`).
    pub const TYPE_HEAP: u32 = 21;
    /// `ERTS_SIG_Q_TYPE_OFF_HEAP` (`ERTS_MON_LNK_TYPE_MAX + 9`).
    pub const TYPE_OFF_HEAP: u32 = 22;
    /// `ERTS_SIG_Q_TYPE_HEAP_FRAG` (`ERTS_MON_LNK_TYPE_MAX + 10`).
    pub const TYPE_HEAP_FRAG: u32 = 23;
    /// `ERTS_SIG_Q_TYPE_CLA`.
    pub const TYPE_CLA: u32 = 24;

    /// `ERTS_SIG_ALTACT_SIG_X_PRIO`.
    pub const ALTACT_PRIO: u32 = 1 << 0;
    /// `ERTS_SIG_ALTACT_SIG_X_TOKEN`.
    pub const ALTACT_TOKEN: u32 = 1 << 1;
    /// `ERTS_SIG_ALTACT_SIG_X_ALIAS`.
    pub const ALTACT_ALIAS: u32 = 1 << 2;

    const OP_BITS: u32 = 8;
    const OP_MASK: u32 = (1 << OP_BITS) - 1;
    const TYPE_BITS: u32 = 8;
    const TYPE_SHIFT: u32 = OP_BITS;
    const TYPE_MASK: u32 = (1 << TYPE_BITS) - 1;
    const XTRA_SHIFT: u32 = OP_BITS + TYPE_BITS;
    /// `_HEADER_ARITY_OFFS`.
    const HEADER_ARITY_OFFS: u32 = 6;
    /// `_TAG_HEADER_EXTERNAL_PID`.
    const TAG_HEADER_EXTERNAL_PID: usize = crate::EXTERNAL_PID as usize;

    /// `ERTS_PROC_SIG_XTRA` bit: the node is the header of its host structure (a monitor half,
    /// a link, an unlink operation, a receive marker) and holds no value of its own.
    pub const XTRA_HOST: u32 = 1;
    /// `ERTS_PROC_SIG_XTRA` bit of a signal node whose heap fragment follows it in the same
    /// allocation (`ERTS_MSG_COMBINED_HFRAG`).
    pub const XTRA_HFRAG: u32 = 2;

    /// The tag of a message node without (`ERTS_MSG_COMBINED_HFRAG` clear) or with an inline
    /// fragment.
    pub const fn msg_tag(hfrag: bool) -> usize {
        1 | ((hfrag as usize) << HEADER_ARITY_OFFS)
    }

    /// `ERTS_PROC_SIG_MAKE_TAG`.
    pub const fn make_tag(op: u32, ty: u32, xtra: u32) -> usize {
        (((((ty & TYPE_MASK) << TYPE_SHIFT) | (op & OP_MASK)) | (xtra << XTRA_SHIFT)) as usize)
            << HEADER_ARITY_OFFS
            | TAG_HEADER_EXTERNAL_PID
    }

    /// `ERTS_SIG_IS_NON_MSG_TAG` (erl_message.h, OTP-29.1.1).
    pub const fn is_signal(tag: usize) -> bool {
        tag & ((1 << HEADER_ARITY_OFFS) - 1) == TAG_HEADER_EXTERNAL_PID
    }

    /// `ERTS_PROC_SIG_OP`.
    pub const fn op(tag: usize) -> u32 {
        (tag >> HEADER_ARITY_OFFS) as u32 & OP_MASK
    }

    /// `ERTS_PROC_SIG_TYPE`.
    pub const fn ty(tag: usize) -> u32 {
        ((tag >> HEADER_ARITY_OFFS) as u32 >> TYPE_SHIFT) & TYPE_MASK
    }

    /// `ERTS_PROC_SIG_XTRA`.
    pub const fn xtra(tag: usize) -> u32 {
        (tag >> HEADER_ARITY_OFFS) as u32 >> XTRA_SHIFT
    }

    /// A locally prepared alternative-action message carries the fragment kind in its type.
    // Port of erts/emulator/beam/erl_proc_sig_queue.h (ERTS_SIG_IS_*_ALTACT_MSG_TAG), OTP-29.1.1.
    pub const fn is_local_altact(tag: usize) -> bool {
        is_signal(tag)
            && op(tag) == OP_ALTACT_MSG
            && matches!(ty(tag), TYPE_HEAP | TYPE_OFF_HEAP | TYPE_HEAP_FRAG)
    }

    /// Whether the node of `tag` is the header of its host structure.
    pub const fn is_host(tag: usize) -> bool {
        is_signal(tag) && !is_local_altact(tag) && xtra(tag) & XTRA_HOST != 0
    }

    /// Whether the node of `tag` is followed by an inline heap fragment.
    pub const fn has_hfrag(tag: usize) -> bool {
        if is_local_altact(tag) {
            ty(tag) == TYPE_OFF_HEAP
        } else if is_signal(tag) {
            xtra(tag) & XTRA_HFRAG != 0
        } else {
            tag >> HEADER_ARITY_OFFS & 1 != 0
        }
    }

    /// `tag` of a signal with the host bit set or cleared.
    pub const fn with_host(tag: usize, host: bool) -> usize {
        let bit = (XTRA_HOST << XTRA_SHIFT << HEADER_ARITY_OFFS) as usize;
        if host { tag | bit } else { tag & !bit }
    }

    /// `tag` with the inline-fragment bit of its kind set.
    pub const fn with_hfrag(tag: usize) -> usize {
        if is_local_altact(tag) {
            tag
        } else if is_signal(tag) {
            tag | ((XTRA_HFRAG << XTRA_SHIFT << HEADER_ARITY_OFFS) as usize)
        } else {
            tag | (1 << HEADER_ARITY_OFFS)
        }
    }
}

/// What a signal value type provides so that a queue can take a value out of a node that is the
/// header of a host structure. erts has no such step: it switches on `ERTS_PROC_SIG_OP(tag)`
/// and reads the host structure in place (`erts_proc_sig_handle_incoming`,
/// `erts_proc_sig_destroy`); the value layer of this port needs the value for that switch.
pub trait SignalHost: Sized {
    /// Offset in bytes from the `state` field of an in-queue of this host type to `p->state`
    /// when the process struct keeps that word in its task prefix (erts `offsetof(Process,
    /// state)`); `None` when the in-queue holds the word itself. An in-queue of a host type with
    /// an offset exists only inside the process struct the offset was computed for.
    const STATE_WORD_DELTA: Option<isize> = None;
    /// Whether a node of this type without a heap fragment is an `ErtsMessageRef`, allocated by
    /// `message_ref_alloc` from the pool [`erts_init_message`] created for its size. Nodes of any
    /// other type come from the `ERTS_ALC_T_MSG` allocator, as erts allocates every other
    /// signal structure with its own type.
    const MESSAGE_REF: bool = false;
    /// Make the value of a host-overlaid node of `tag` and give the host
    /// structure to it.
    ///
    /// # Safety
    ///
    /// `header` is a node written by [`OwnedSignal::host_node`] with this `tag`, not taken
    /// out before.
    unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self;
}

/// The prefix shared by all queued nodes (`ErtsSignalCommon`).
// Port of erts/emulator/beam/erl_proc_sig_queue.h (ErtsSignalCommon), OTP-29.1.1.
#[repr(C)]
pub struct SignalNode<T> {
    /// The next node of the queue holding this one (`next`).
    pub next: Option<NonNull<SignalNode<T>>>,
    /// `ErtsSignalCommon.specific.next` of a queued non-message signal: the `next` field that
    /// points at the next non-message signal of its queue, null for the last one.
    pub(crate) specific: *mut Option<NonNull<SignalNode<T>>>,
    /// `ErtsSignalCommon.tag`, see [`sigtag`].
    pub(crate) tag: Term,
    pub(crate) value_type: PhantomData<T>,
}

/// A standalone message heap fragment with its terms and linked off-heap owners.
/// Port of `ErlHeapFragment` in erts/emulator/beam/erl_message.h, OTP-29.1.1.
pub struct MessageHeapBlock {
    fragment: NodeFragment,
}

impl MessageHeapBlock {
    /// Allocate one message fragment with room for `words` terms.
    pub fn with_words(words: usize) -> Self {
        Self {
            fragment: NodeFragment::new_message_buffer(words),
        }
    }

    /// Number of initialized message words.
    pub fn len(&self) -> usize {
        self.fragment.len()
    }

    /// Whether the fragment contains no message words.
    pub fn is_empty(&self) -> bool {
        self.fragment.is_empty()
    }

    /// The initialized message words.
    pub fn words(&self) -> &[u64] {
        self.fragment.words()
    }

    /// Preserve the partial reply at the next allocation word while auxiliary work yields.
    // Port of erts/emulator/beam/erl_db.c (ets_all_reply), OTP-29.1.1.
    pub fn store_yielded_term(&mut self, term: Term) {
        let (mem, allocated) = self.fragment.head_bounds();
        let used = self.len();
        assert!(used < allocated);
        store(mem.wrapping_add(used), term.0);
    }

    /// Read the partial reply before the next allocation overwrites its saved word.
    pub fn yielded_term(&self) -> Term {
        let (mem, allocated) = self.fragment.head_bounds();
        let used = self.len();
        assert!(used < allocated);
        Term(crate::raw::load(mem.wrapping_add(used) as usize))
    }

    /// Shrink a completed message buffer, updating pointers if the fragment moves.
    // Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
    pub fn resize_to_used(&mut self, root: &mut Term) {
        raw::resize_message_buffer(&mut self.fragment, root);
    }

    /// Give up the standalone heap fragment.
    pub fn into_fragment(self) -> NodeFragment {
        self.fragment
    }
}

impl HeapAlloc for MessageHeapBlock {
    fn allocator_identity(&self) -> usize {
        self.fragment.as_ptr() as usize
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        self.fragment.fragment_mut().alloc(words)
    }
    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        let (_, allocated) = self.fragment.head_bounds();
        if self.len().checked_add(words)?.checked_add(extra)? > allocated {
            return None;
        }
        self.alloc(words)
    }
    fn release(&mut self, end: *mut u64, start: *mut u64) {
        let base = self.fragment.as_ptr() as usize;
        let used_end = base.saturating_add(self.len().saturating_mul(8));
        let start = start as usize;
        if start >= base
            && start <= used_end
            && end as usize == used_end
            && (start - base).is_multiple_of(8)
        {
            self.fragment.set_head_used((start - base) / 8);
        }
    }
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        self.fragment.fragment_mut().retain_binary(binary);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        self.fragment
            .fragment_mut()
            .link_bin_ref(bin_ref, writable, overhead_words, owner);
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.fragment.fragment_mut().add_bin_vheap(words);
    }
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        self.fragment.fragment_mut().retain_writable_binary(binary);
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        binary: Arc<WritableBinary>,
        bits: usize,
    ) {
        self.fragment
            .fragment_mut()
            .retain_writable_binary_with_apparent_size(binary, bits);
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        self.fragment.fragment_mut().link_node(thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        self.fragment.fragment_mut().link_magic_ref(thing, owner);
    }
    fn supports_magic(&self) -> bool {
        true
    }
}

/// Off-heap references owned by a copied term whose words live in caller-provided storage.
///
/// This is used when the owner stores its header and heap words in one allocation.
pub struct InlineHeapOwners(crate::heap::OffHeapLists);

impl InlineHeapOwners {
    /// Create an empty off-heap owner list.
    pub fn new() -> Self {
        Self(crate::heap::OffHeapLists::default())
    }

    /// Transfer the copied identity terms' off-heap chain to a monitor's `uptr.ohhp`.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_create), OTP-29.1.1.
    pub fn take_monitor_off_heap_head(&mut self) -> usize {
        debug_assert_eq!(self.0.wrt_bins, 0);
        std::mem::take(&mut self.0.off_heap_first)
    }
}

impl Default for InlineHeapOwners {
    fn default() -> Self {
        Self::new()
    }
}

/// A bounded heap allocator over caller-provided, uninitialized words.
pub struct InlineHeapAlloc<'a> {
    words: &'a mut [std::mem::MaybeUninit<u64>],
    owners: &'a mut InlineHeapOwners,
    used: usize,
}

impl<'a> InlineHeapAlloc<'a> {
    /// Borrow a word region and its owner header for a term copy.
    pub fn new(
        words: &'a mut [std::mem::MaybeUninit<u64>],
        owners: &'a mut InlineHeapOwners,
    ) -> Self {
        Self {
            words,
            owners,
            used: 0,
        }
    }
}

impl HeapAlloc for InlineHeapAlloc<'_> {
    fn allocator_identity(&self) -> usize {
        self.words.as_ptr() as usize
    }
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let end = self.used.checked_add(words)?;
        if end > self.words.len() {
            return None;
        }
        let pointer = self.words[self.used..].as_mut_ptr().cast::<u64>();
        self.used = end;
        Some(pointer)
    }
    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }
    fn add_bin_vheap(&mut self, _words: u64) {}
    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        self.add_bin_vheap((binary.capacity() / 8) as u64);
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        _binary: Arc<WritableBinary>,
        bits: usize,
    ) {
        self.add_bin_vheap((bits.div_ceil(8) / 8) as u64);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let head = if writable {
            &mut self.owners.0.wrt_bins
        } else {
            &mut self.owners.0.off_heap_first
        };
        store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.owners.0.overhead = self.owners.0.overhead.saturating_add(overhead_words);
    }
    fn supports_writable_binary(&self) -> bool {
        true
    }
    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.owners.0.off_heap_first, thing, node);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.owners.0.off_heap_first,
            &mut self.owners.0.overhead,
            thing,
            owner,
        );
    }
    fn supports_magic(&self) -> bool {
        true
    }
}

/// The layout of a node of `T` with an inline fragment of `words`, and the offset of the
/// fragment header (0 when `words` is 0).
fn node_layout<T>(words: usize) -> (Layout, usize) {
    let node = Layout::new::<crate::raw::AllocatedSignal<T>>();
    if words == 0 {
        return (node.pad_to_align(), 0);
    }
    let (with_header, header_offset) = node
        .extend(Layout::new::<HeapFragment>())
        .expect("message size fits");
    let (layout, _) = with_header
        .extend(Layout::array::<u64>(words).expect("message size fits"))
        .expect("message size fits");
    (layout.pad_to_align(), header_offset)
}

/// The offset of the heap fragment header after a node of `T`; it does not depend on the
/// fragment's size.
fn fragment_header_offset<T>() -> usize {
    node_layout::<T>(1).1
}

/// Size of the header of a host-overlaid node, which its host structure has to leave free in
/// transit.
pub const NODE_HEADER_BYTES: usize = crate::raw::NODE_HEADER_BYTES;

/// The words of a fragment start right after its header.
fn fragment_words_ptr(header: NonNull<HeapFragment>) -> *mut u64 {
    header
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(std::mem::size_of::<HeapFragment>())
        .cast()
}

/// A signal node owned outside any queue: the sender before it enqueues, or the receiver after
/// it took the node out of a queue.
pub struct OwnedSignal<T: SignalHost> {
    /// A host-overlaid node is replaced by an allocated one when a reader needs the value in
    /// place.
    node: Cell<NonNull<SignalNode<T>>>,
    _value: PhantomData<T>,
}

// SAFETY: the handle owns its node like a `Box` owns its value; the inline fragment holds only
// words and off-heap owners, which are `Send`.
unsafe impl<T: SignalHost + Send> Send for OwnedSignal<T> {}

impl<T: SignalHost> OwnedSignal<T> {
    /// Bytes allocated for a node before its optional heap fragment.
    pub const NODE_BYTES: usize = std::mem::size_of::<crate::raw::AllocatedSignal<T>>();

    /// Offset of the value in an allocated node.
    pub const VALUE_OFFSET: usize = std::mem::offset_of!(crate::raw::AllocatedSignal<T>, value);

    /// A node for `value` without a heap fragment (`erts_alloc_message(0, NULL)`), with the tag
    /// word `tag` ([`sigtag`]).
    pub fn new(tag: usize, value: T) -> Self {
        Self::with_heap_fragment(tag, value, 0)
    }

    /// A node for `value` with an inline heap fragment of `words` (`erts_alloc_message(sz,
    /// &hp)`), empty until [`OwnedSignal::heap_fragment`] allocates in it. The tag gets the
    /// inline-fragment bit when `words` is not 0.
    pub fn with_heap_fragment(tag: usize, value: T, words: usize) -> Self {
        let (layout, header_offset) = node_layout::<T>(words);
        assert!(
            layout.align() <= std::mem::align_of::<u64>(),
            "allocator blocks are word aligned"
        );
        let block = if words == 0 && T::MESSAGE_REF {
            arinsal_alloc::typed::msg_ref_alloc(layout.size()).map(|block| block.as_non_null())
        } else {
            arinsal_alloc::typed::msg_alloc(layout.size())
        };
        let Ok(block) = block else {
            std::alloc::handle_alloc_error(layout)
        };
        let node = block.cast::<SignalNode<T>>();
        let tag = if words == 0 {
            tag
        } else {
            sigtag::with_hfrag(tag)
        };
        crate::raw::node_write(node, tag, value, header_offset, words);
        Self {
            node: Cell::new(node),
            _value: PhantomData,
        }
    }

    /// A node that is the header of another structure, queued as the signal itself, with the
    /// tag `tag` (which gets the host bit). [`SignalHost::take_host`]
    /// makes the signal value from the structure when the node is taken out of its queue, and
    /// gives up the structure to the value; until then no value exists.
    ///
    /// Contract: `header` points to [`NODE_HEADER_BYTES`] bytes, word aligned, that nothing else
    /// uses until the node is taken out; `take_host` is valid once, for that node.
    pub fn host_node(header: NonNull<u8>, tag: usize) -> Self {
        debug_assert!(sigtag::is_signal(tag));
        crate::raw::node_header_write::<T>(header, sigtag::with_host(tag, true));
        Self {
            node: Cell::new(header.cast()),
            _value: PhantomData,
        }
    }

    fn tag_word(node: NonNull<SignalNode<T>>) -> usize {
        crate::raw::node_tag(node.cast())
    }

    /// The tag word of the node (`ErtsSignalCommon.tag`).
    pub fn tag(&self) -> usize {
        Self::tag_word(self.node.get())
    }

    /// [`OwnedSignal::tag`] of a node a queue holds.
    ///
    /// Contract: `node` is a live node of this type.
    pub fn tag_of(node: NonNull<SignalNode<T>>) -> usize {
        Self::tag_word(node)
    }

    /// Read the node's header, including when it is the start of a host structure.
    pub fn raw_header(&self) -> NonNull<u8> {
        self.node.get().cast()
    }

    /// Terminate a detached node's link before reusing it as a one-node message.
    #[inline]
    pub fn clear_next(&mut self) {
        store(self.node.get().as_ptr().cast::<u64>(), 0);
    }

    /// Set the tag word of a node not yet queued, keeping its inline-fragment bit: the kind of
    /// a message is known only after its node is allocated (`erts_send_message` makes it an
    /// `ERTS_SIG_Q_OP_ALTACT_MSG` signal once the alias and priority are known).
    pub fn set_tag(&mut self, tag: usize) {
        Self::set_tag_of(self.node.get(), tag);
    }

    /// Set the tag without changing the inline-fragment bit.
    ///
    /// Contract: the caller owns the live value-carrying node, which may still be linked.
    pub fn set_tag_of(node: NonNull<SignalNode<T>>, tag: usize) {
        let previous = Self::tag_word(node);
        debug_assert!(!sigtag::is_host(previous), "a host node keeps its tag");
        let tag = if sigtag::has_hfrag(previous) {
            sigtag::with_hfrag(tag)
        } else {
            tag
        };
        crate::raw::node_set_tag(node.cast(), tag);
    }

    /// `specific.next` of a node a queue holds (`ErtsSignalCommon.specific.next`).
    ///
    /// Contract: `node` is a live node of this type.
    #[inline(always)]
    pub fn specific_of(node: NonNull<SignalNode<T>>) -> *mut Option<NonNull<SignalNode<T>>> {
        crate::raw::node_specific(node)
    }

    /// Set `specific.next` of a node the caller's queue holds.
    ///
    /// Contract: `node` is a live node of this type that the caller's queue owns.
    #[inline(always)]
    pub fn set_specific_of(
        node: NonNull<SignalNode<T>>,
        specific: *mut Option<NonNull<SignalNode<T>>>,
    ) {
        crate::raw::node_set_specific(node, specific);
    }

    /// `mlenoffs` of a node a queue holds (`ErtsNonMsgSignal.mlenoffs`).
    ///
    /// Contract: as [`OwnedSignal::specific_of`].
    #[inline(always)]
    pub fn mlenoffs_of(node: NonNull<SignalNode<T>>) -> isize {
        crate::raw::node_mlenoffs(node)
    }

    /// Set `mlenoffs` of a node the caller's queue holds.
    ///
    /// Contract: as [`OwnedSignal::set_specific_of`].
    #[inline(always)]
    pub fn set_mlenoffs_of(node: NonNull<SignalNode<T>>, mlenoffs: isize) {
        crate::raw::node_set_mlenoffs(node, mlenoffs);
    }

    /// Whether the node is still the header of its structure, with no value yet: always a
    /// non-message signal.
    pub fn is_host(&self) -> bool {
        sigtag::is_host(self.tag())
    }

    /// The value of a node a queue holds; `None` for a host-overlaid node, which has none yet.
    ///
    /// Contract: `node` is a live node of this type, not written while the reference is in use.
    pub fn value_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a T> {
        (!sigtag::is_host(Self::tag_word(node))).then(|| crate::raw::node_value(node))
    }

    /// [`OwnedSignal::value_of`], mutably.
    ///
    /// Contract: `node` is a live node of this type, not otherwise used while the reference is
    /// in use.
    pub fn value_mut_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a mut T> {
        (!sigtag::is_host(Self::tag_word(node))).then(|| crate::raw::node_value_mut(node))
    }

    /// Take the value of a host-overlaid node out of its structure; the node is not used
    /// afterwards.
    fn take_host(node: NonNull<SignalNode<T>>) -> T {
        let tag = Self::tag_word(node);
        // SAFETY: the node was written by `host_node` with this tag and is taken once.
        unsafe { T::take_host(tag, node.cast()) }
    }

    /// Give a host-overlaid node the allocated storage of an ordinary one, for a reader that
    /// needs the value in place. The structure of the node now belongs to the value.
    fn realise(&self) {
        if !self.is_host() {
            return;
        }
        let tag = sigtag::with_host(self.tag(), false);
        let value = Self::take_host(self.node.get());
        let block = Self::new(tag, value);
        self.node.set(block.into_raw());
    }

    fn header(&self) -> Option<NonNull<HeapFragment>> {
        let tag = self.tag();
        if sigtag::is_host(tag) || !sigtag::has_hfrag(tag) {
            return None;
        }
        // The header sits where `node_layout` put it, inside the handle's allocation.
        NonNull::new(
            self.node
                .get()
                .as_ptr()
                .cast::<u8>()
                .wrapping_add(fragment_header_offset::<T>())
                .cast(),
        )
    }

    /// The inline heap fragment, to allocate the message data in.
    pub fn heap_fragment(&mut self) -> Option<FragmentMut<'_>> {
        self.header().map(|header| FragmentMut {
            header,
            _node: PhantomData,
        })
    }

    /// The used words of the inline heap fragment.
    pub fn fragment_words(&self) -> Option<&[u64]> {
        let header = self.header()?;
        // SAFETY: the handle borrows the node; the first `used_size` words were written by
        // allocations of the fragment.
        unsafe {
            let used = (*header.as_ptr()).used_size;
            Some(std::slice::from_raw_parts(fragment_words_ptr(header), used))
        }
    }

    /// Visit the used words of the inline fragment and the rest of its chain.
    pub fn for_each_inline_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        self.header()
            .is_some_and(|header| visit_fragment_words(header.as_ptr(), visit))
    }

    /// [`OwnedSignal::fragment_words`] of a node a queue holds.
    ///
    /// # Safety
    ///
    /// `node` is a live node of this type, not written while the returned words are in use.
    pub unsafe fn fragment_words_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a [u64]> {
        let handle = std::mem::ManuallyDrop::new(Self {
            node: Cell::new(node),
            _value: PhantomData,
        });
        let header = handle.header()?;
        // SAFETY: the caller keeps the node live; the first `used_size` words were written by
        // allocations of the fragment.
        unsafe {
            let used = (*header.as_ptr()).used_size;
            Some(std::slice::from_raw_parts(fragment_words_ptr(header), used))
        }
    }

    /// The off-heap overhead the inline fragment adds to a receiver (`off_heap.overhead`
    /// plus the virtual binary heap words).
    pub fn fragment_bin_vheap(&self) -> u64 {
        // SAFETY: the handle borrows the node, so the header is live.
        self.header()
            .map_or(0, |header| unsafe { (*header.as_ptr()).off_heap.overhead })
    }

    /// Free the node, giving back the signal (`erts_free_message`). An inline fragment is
    /// released with it.
    pub fn into_value(self) -> T {
        let (value, fragment) = self.split_fragment();
        drop(fragment);
        value
    }

    /// Move the signal out and keep the inline fragment, if any, as a fragment of its own
    /// (`erts_shrink_message` to a message reference, the data left behind).
    pub fn split_fragment(self) -> (T, Option<NodeFragment>) {
        let header = self.header();
        let node = self.into_raw();
        // SAFETY: the handle owned the node; the value is read out exactly once, and the memory
        // either moves to the returned fragment, goes back to its embedding storage, or is
        // released here.
        unsafe {
            if sigtag::is_host(Self::tag_word(node)) {
                return (Self::take_host(node), None);
            }
            let value = crate::raw::node_take_value(node);
            match header {
                Some(header) => {
                    if (*header.as_ptr()).used_size == 0 && (*header.as_ptr()).next.is_null() {
                        // `erts_shrink_message(..., 0, ...)` frees the combined MSG block; the
                        // caller that retains a queue node replaces it with a MSG_REF node.
                        crate::raw::free_message_fragment(header, node.cast());
                        (value, None)
                    } else {
                        (
                            value,
                            Some(NodeFragment {
                                memory: node.cast(),
                                header,
                            }),
                        )
                    }
                }
                None => {
                    Self::free_ref_node(node);
                    (value, None)
                }
            }
        }
    }

    /// Free a node without an inline fragment, allocated by [`OwnedSignal::with_heap_fragment`]
    /// with no words.
    #[inline]
    fn free_ref_node(node: NonNull<SignalNode<T>>) {
        crate::raw::free_ref_node(node.cast(), T::MESSAGE_REF);
    }

    /// `erts_free_message` of a node whose value owns nothing any more (its data was adopted
    /// by the receiver, `erts_save_message_in_proc`): the node is freed and its value is not
    /// dropped. A value that still owned something would leak it.
    #[inline]
    pub fn free_message(self) {
        let node = self.into_raw();
        let tag = Self::tag_word(node);
        debug_assert!(!sigtag::is_host(tag), "a message node is not host-overlaid");
        if sigtag::has_hfrag(tag) {
            arinsal_alloc::typed::msg_free(node.cast());
        } else {
            Self::free_ref_node(node);
        }
    }

    /// Drop the signal and keep its inline fragment as the data of a received message
    /// (`erts_save_message_in_proc` keeps the message on `msg_frag`).
    pub fn into_fragment(self) -> Option<NodeFragment> {
        self.split_fragment().1
    }

    /// Give up ownership to a queue.
    pub fn into_raw(self) -> NonNull<SignalNode<T>> {
        let node = self.node.get();
        std::mem::forget(self);
        node
    }

    /// Take back ownership of a node a queue held.
    ///
    /// # Safety
    ///
    /// `node` came from [`OwnedSignal::into_raw`] of this type and no other owner is left.
    pub unsafe fn from_raw(node: NonNull<SignalNode<T>>) -> Self {
        Self {
            node: Cell::new(node),
            _value: PhantomData,
        }
    }
}

impl<T: SignalHost> std::ops::Deref for OwnedSignal<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.realise();
        crate::raw::node_value(self.node.get())
    }
}

impl<T: SignalHost> std::ops::DerefMut for OwnedSignal<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.realise();
        crate::raw::node_value_mut(self.node.get())
    }
}

impl<T: SignalHost> Drop for OwnedSignal<T> {
    /// `erts_cleanup_messages` of one node: drop the signal and its fragment, then free it.
    fn drop(&mut self) {
        let header = self.header();
        if sigtag::is_host(Self::tag_word(self.node.get())) {
            drop(Self::take_host(self.node.get()));
            return;
        }
        crate::raw::node_drop_value(self.node.get());
        if let Some(header) = header {
            drop(NodeFragment {
                memory: self.node.get().cast(),
                header,
            });
        } else {
            Self::free_ref_node(self.node.get());
        }
    }
}

/// Create the message reference pool for nodes of `T` on `schedulers` normal schedulers.
// Port of erts/emulator/beam/erl_message.c (init_message -> init_message_ref_alloc), OTP-29.1.1.
pub fn erts_init_message<T: SignalHost>(schedulers: usize) {
    debug_assert!(T::MESSAGE_REF);
    assert!(
        arinsal_alloc::typed::init_message_ref_alloc(node_layout::<T>(0).0.size(), schedulers),
        "init_message runs once, after erts_thr_progress_init"
    );
}

/// erts `ErtsMessage.data` (erl_message.h, the `ErtsMessageData` union): one word holding
/// either the attached data of a message (`T` in a [`FixOrBox`]) or its standalone heap
/// fragment (`data.heap_frag`, a [`NodeFragment::new_message_buffer`] block). The heap
/// fragment is tagged with bit 1, which a [`FixOrBox`] word never sets.
pub struct MessageData<T, const TYPE: u32> {
    tagged: NonNull<T>,
    _owns: PhantomData<FixOrBox<T, TYPE>>,
}

// SAFETY: the word owns either a `FixOrBox<T>` or a message buffer, both `Send` for `T: Send`.
unsafe impl<T: Send, const TYPE: u32> Send for MessageData<T, TYPE> {}

const HEAP_FRAG_TAG: usize = 2;

impl<T, const TYPE: u32> MessageData<T, TYPE> {
    /// Attached data.
    pub fn attached(data: FixOrBox<T, TYPE>) -> Self {
        let tagged = data.into_raw();
        debug_assert_eq!(tagged.as_ptr() as usize & HEAP_FRAG_TAG, 0);
        Self {
            tagged,
            _owns: PhantomData,
        }
    }

    /// A standalone heap fragment (`data.heap_frag`).
    pub fn heap_frag(fragment: NodeFragment) -> Self {
        assert!(
            fragment.is_message_buffer(),
            "data.heap_frag is a message buffer"
        );
        let header = fragment.header;
        std::mem::forget(fragment);
        Self {
            tagged: header.map_addr(|address| address | HEAP_FRAG_TAG).cast(),
            _owns: PhantomData,
        }
    }

    fn is_heap_frag(&self) -> bool {
        self.tagged.as_ptr() as usize & HEAP_FRAG_TAG != 0
    }

    fn header(&self) -> Option<NonNull<HeapFragment>> {
        self.is_heap_frag().then(|| {
            self.tagged
                .map_addr(|address| {
                    NonZeroUsize::new(address.get() & !HEAP_FRAG_TAG).expect("aligned header")
                })
                .cast()
        })
    }

    /// The attached data, unless this is a heap fragment.
    pub fn as_attached(&self) -> Option<&T> {
        // SAFETY: an untagged word is owned by this handle as a `FixOrBox`.
        (!self.is_heap_frag()).then(|| &*unsafe { FixOrBox::<T, TYPE>::raw_value(self.tagged) })
    }

    /// [`MessageData::as_attached`], mutably.
    pub fn as_attached_mut(&mut self) -> Option<&mut T> {
        // SAFETY: as in `as_attached`, borrowed exclusively.
        (!self.is_heap_frag()).then(|| unsafe { FixOrBox::<T, TYPE>::raw_value(self.tagged) })
    }

    /// The used words of the heap fragment.
    pub fn heap_frag_words(&self) -> Option<&[u64]> {
        let header = self.header()?;
        // SAFETY: the handle owns the buffer; its first `used_size` words were written.
        unsafe {
            let used = (*header.as_ptr()).used_size;
            Some(std::slice::from_raw_parts(fragment_words_ptr(header), used))
        }
    }

    /// Total initialized words in the heap-fragment chain.
    pub fn heap_frag_size(&self) -> Option<usize> {
        let mut header = self.header()?.as_ptr();
        let mut words = 0usize;
        while !header.is_null() {
            words = words.saturating_add(crate::raw::message_fragment_used_size(header));
            header = crate::raw::message_fragment_next(header);
        }
        Some(words)
    }

    /// Whether any fragment in the chain points into `area`.
    pub fn heap_frag_has_heap_reference(
        &self,
        mut is_area_pointer: impl FnMut(Term) -> bool,
    ) -> bool {
        let Some(mut header) = self.header().map(NonNull::as_ptr) else {
            return false;
        };
        while !header.is_null() {
            if crate::ProcessHeap::words_have_heap_reference(
                crate::raw::message_fragment_words(header),
                &mut is_area_pointer,
            ) {
                return true;
            }
            header = crate::raw::message_fragment_next(header);
        }
        false
    }

    /// The heap fragment, to move its data out.
    pub fn heap_frag_mut(&mut self) -> Option<FragmentMut<'_>> {
        self.header().map(|header| FragmentMut {
            header,
            _node: PhantomData,
        })
    }

    /// Visit each used word range in `data.heap_frag`, stopping when `visit` returns true.
    pub fn for_each_heap_fragment(&self, visit: impl FnMut(&[u64]) -> bool) -> bool {
        self.header()
            .is_some_and(|header| visit_fragment_words(header.as_ptr(), visit))
    }

    /// The heap fragment as an owned buffer, or the attached data back.
    pub fn into_heap_frag(self) -> Result<NodeFragment, Self> {
        match self.header() {
            Some(header) => {
                std::mem::forget(self);
                Ok(NodeFragment {
                    memory: header.cast(),
                    header,
                })
            }
            None => Err(self),
        }
    }
}

impl<T, const TYPE: u32> Drop for MessageData<T, TYPE> {
    fn drop(&mut self) {
        match self.header() {
            Some(header) => drop(NodeFragment {
                memory: header.cast(),
                header,
            }),
            // SAFETY: an untagged word came from `FixOrBox::into_raw` and is owned here.
            None => drop(unsafe { FixOrBox::<T, TYPE>::from_raw(self.tagged) }),
        }
    }
}

/// The inline heap fragment of a message node whose signal is gone: kept with its node memory
/// while the data is in use (a received message on the process's fragment list).
pub struct NodeFragment {
    memory: NonNull<u8>,
    header: NonNull<HeapFragment>,
}

// SAFETY: the fragment owns its memory exclusively; its words and off-heap owners are `Send`.
unsafe impl Send for NodeFragment {}

impl NodeFragment {
    /// A standalone message heap fragment with room for `words` (`new_message_buffer`): the
    /// header and the words in one `ERTS_ALC_T_HEAP_FRAG` block, which is its own memory. A
    /// message refers to it as `data.heap_frag`.
    // Port of erts/emulator/beam/erl_message.c (new_message_buffer), OTP-29.1.1.
    pub fn new_message_buffer(words: usize) -> Self {
        Self::new_message_buffer_with_used(words, 0)
    }

    /// A new message fragment with `used` initialized words and `extra` free words.
    // Port of `new_heap_frag` used by `alloc_heap_heavy` in erts/emulator/beam/erl_nif.c,
    // OTP-29.1.1.
    pub fn new_message_buffer_with_extra(used: usize, extra: usize) -> Self {
        Self::new_message_buffer_with_used(
            used.checked_add(extra).expect("heap fragment size fits"),
            used,
        )
    }

    fn new_message_buffer_with_used(words: usize, used: usize) -> Self {
        debug_assert!(used <= words);
        let header = NonNull::new(HeapFrag::new_message_buffer(words, used).as_ptr())
            .expect("new heap fragment");
        Self {
            memory: header.cast(),
            header,
        }
    }

    /// The fragment to allocate message data in.
    pub fn fragment_mut(&mut self) -> FragmentMut<'_> {
        FragmentMut {
            header: self.header,
            _node: PhantomData,
        }
    }

    /// Whether this is a standalone heap fragment (`data.heap_frag`), not the inline fragment
    /// of a combined message node.
    fn is_message_buffer(&self) -> bool {
        self.memory == self.header.cast()
    }

    /// The first word (`mem`).
    pub fn as_ptr(&self) -> *const u64 {
        fragment_words_ptr(self.header)
    }

    /// Address of the `ErlHeapFragment` recorded by a heap-fragment ALTACT message.
    pub fn header_address(&self) -> usize {
        self.header.as_ptr() as usize
    }

    /// Words that hold objects (`used_size`).
    pub fn len(&self) -> usize {
        self.fragment_areas()
            .map(|(_, used)| used)
            .fold(0, usize::saturating_add)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The used words.
    pub fn words(&self) -> &[u64] {
        crate::raw::message_fragment_words(self.header.as_ptr())
    }

    /// Walk the fragments in `data.heap_frag`, newest first.
    pub(crate) fn for_each_fragment(&self, mut visit: impl FnMut(&[u64])) {
        let mut header = self.header.as_ptr();
        while !header.is_null() {
            visit(crate::raw::message_fragment_words(header));
            header = crate::raw::message_fragment_next(header);
        }
    }

    /// Walk and mutate the fragments in `data.heap_frag`, newest first.
    pub(crate) fn for_each_fragment_mut(&mut self, mut visit: impl FnMut(&mut FragmentMut<'_>)) {
        let mut header = self.header.as_ptr();
        while !header.is_null() {
            let next = crate::raw::message_fragment_next(header);
            let mut fragment = FragmentMut {
                header: NonNull::new(header).expect("message fragment chain has a head"),
                _node: PhantomData,
            };
            visit(&mut fragment);
            header = next;
        }
    }

    /// The used word ranges of the fragments, newest first.
    pub(crate) fn fragment_areas(&self) -> NodeFragmentAreas<'_> {
        NodeFragmentAreas {
            next: self.header.as_ptr(),
            _fragment: PhantomData,
        }
    }

    /// Whether the fragment is followed by another message fragment.
    pub(crate) fn has_next(&self) -> bool {
        !crate::raw::message_fragment_next(self.header.as_ptr()).is_null()
    }

    /// Put a newer standalone fragment in front of this chain.
    pub fn prepend(&mut self, fragment: NodeFragment) {
        debug_assert!(fragment.is_message_buffer());
        crate::raw::message_fragment_set_next(fragment.header.as_ptr(), self.header.as_ptr());
        self.header = fragment.header;
        self.memory = fragment.memory;
        std::mem::forget(fragment);
    }

    /// The word allocation bounds of the head fragment.
    pub fn head_bounds(&self) -> (*mut u64, usize) {
        let header = self.header.as_ptr();
        (
            crate::raw::message_fragment_mem(header),
            crate::raw::message_fragment_alloc_size(header),
        )
    }

    /// Set the head fragment's `used_size` to the environment's current heap pointer.
    pub fn set_head_used(&mut self, used: usize) {
        crate::raw::message_fragment_set_used_size(self.header.as_ptr(), used);
    }

    /// Cover the unused part of the allocated control area with a heap filler.
    // Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler), OTP-29.1.1.
    pub fn write_heap_filler(&mut self, end: usize) {
        let used = crate::raw::message_fragment_used_size(self.header.as_ptr());
        if end > used {
            let words = end - used;
            let filler = self.fragment_mut().alloc_halloc(words);
            crate::raw::store(
                filler as usize,
                (((words - 1) as u64) << 6) | crate::POS_BIG,
            );
            // Fragment readers borrow these words as a Rust slice.
            for index in 1..words {
                crate::raw::store(filler.wrapping_add(index) as usize, 0);
            }
        }
    }

    pub(crate) fn into_mbuf(self) -> MbufList {
        assert!(self.is_message_buffer());
        let head = self.header.as_ptr();
        std::mem::forget(self);
        MbufList::from_head(head)
    }
}

impl Drop for NodeFragment {
    fn drop(&mut self) {
        let head = self.header.as_ptr();
        let standalone = if self.is_message_buffer() {
            head
        } else {
            let next = crate::raw::message_fragment_next(head);
            crate::raw::free_message_fragment(self.header, self.memory);
            next
        };
        drop(MbufList::from_head(standalone));
    }
}

/// The fragment chain and off-heap owner of an `ErtsHeapFactory` in `FACTORY_MESSAGE` mode.
// Port of erts/emulator/beam/erl_message.c (erts_factory_selfcontained_message_init,
// erts_reserve_heap__, erts_factory_trim_and_close), OTP-29.1.1.
pub(crate) struct MessageHeapFactory {
    fragments: NodeFragment,
    off_heap: usize,
    hp: usize,
    hp_end: usize,
}

impl MessageHeapFactory {
    pub(crate) fn new(reserve: usize) -> Self {
        let fragments = NodeFragment::new_message_buffer(reserve);
        let off_heap = fragments.header.as_ptr().expose_provenance();
        let hp = fragments.head_bounds().0.expose_provenance();
        let hp_end = hp + reserve * size_of::<u64>();
        Self {
            fragments,
            off_heap,
            hp,
            hp_end,
        }
    }

    pub(crate) fn produce(&mut self, words: usize, extra: usize) -> (*mut u64, FragmentMut<'_>) {
        let bytes = words * size_of::<u64>();
        if bytes > self.hp_end - self.hp {
            let used = self.commit_head();
            let old = self.fragments.header.as_ptr();
            let fragment = NodeFragment::new_message_buffer(words + extra);
            self.hp = fragment.head_bounds().0.expose_provenance();
            self.hp_end = self.hp + (words + extra) * size_of::<u64>();
            if used == 0 {
                let next = crate::raw::message_fragment_next(old);
                crate::raw::message_fragment_set_next(old, std::ptr::null_mut());
                crate::raw::message_fragment_set_next(fragment.header.as_ptr(), next);
                if self.off_heap == old.addr() {
                    debug_assert_eq!(self.fragments.fragment_mut().owners_mut().first, 0);
                    self.off_heap = fragment.header.as_ptr().expose_provenance();
                }
                self.fragments = fragment;
            } else {
                self.fragments.prepend(fragment);
            }
        }
        let start = std::ptr::with_exposed_provenance_mut(self.hp);
        self.hp += bytes;
        let off_heap = FragmentMut {
            header: NonNull::new(std::ptr::with_exposed_provenance_mut(self.off_heap))
                .expect("factory off-heap owner"),
            _node: PhantomData,
        };
        (start, off_heap)
    }

    fn commit_head(&mut self) -> usize {
        let used = (self.hp - self.fragments.head_bounds().0.addr()) / size_of::<u64>();
        self.fragments.set_head_used(used);
        used
    }

    pub(crate) fn trim_and_close(mut self, root: &mut Term) -> NodeFragment {
        self.commit_head();
        if !self.fragments.has_next() {
            raw::resize_message_buffer(&mut self.fragments, root);
        }
        self.fragments
    }
}

fn visit_fragment_words(header: *mut HeapFragment, mut visit: impl FnMut(&[u64]) -> bool) -> bool {
    crate::raw::heap_frag::iter(header)
        .any(|fragment| visit(crate::raw::message_fragment_words(fragment.as_ptr())))
}

/// The process-independent NIF environment heap: a phony process heap cursor followed by
/// a newest-first `ErlHeapFragment` chain.
///
/// Port of `setup_nif_env`, `alloc_heap_heavy`, and `enif_clear_env` in
/// erts/emulator/beam/erl_nif.c, OTP-29.1.1.
pub struct NifEnvHeap {
    phony_heap: [u64; 32],
    hp: *mut u64,
    hp_end: *mut u64,
    heap_frag: Option<NodeFragment>,
    off_heap: ErlOffHeap,
}

impl NifEnvHeap {
    /// Start at the empty phony-process heap; its first allocation creates an `ErlHeapFragment`.
    pub fn new() -> Box<Self> {
        let mut heap = Box::new(Self {
            phony_heap: [0; 32],
            hp: std::ptr::null_mut(),
            hp_end: std::ptr::null_mut(),
            heap_frag: None,
            off_heap: ErlOffHeap::default(),
        });
        let top = heap.phony_heap.as_mut_ptr();
        heap.hp = top;
        heap.hp_end = top;
        heap
    }

    /// Detach `env->heap_frag`, transfer the phony process' off-heap list to its head, and reset
    /// the cursor as `enif_clear_env` does after freeing message buffers.
    pub fn take_message_heap(&mut self) -> Option<NodeFragment> {
        self.flush_env();
        let mut heap_frag = self.heap_frag.take();
        if let Some(fragment) = heap_frag.as_mut() {
            let owners = fragment.fragment_mut().take_owners();
            debug_assert_eq!(owners.first, 0);
            debug_assert_eq!(owners.overhead, 0);
            *fragment.fragment_mut().owners_mut() = std::mem::take(&mut self.off_heap);
        }
        let top = self.phony_heap.as_mut_ptr();
        self.hp = top;
        self.hp_end = top;
        heap_frag
    }

    fn flush_env(&mut self) {
        if let Some(fragment) = self.heap_frag.as_mut() {
            let (mem, _) = fragment.head_bounds();
            let used = (self.hp as usize - mem as usize) / std::mem::size_of::<u64>();
            fragment.set_head_used(used);
        }
    }

    #[inline(always)]
    fn alloc_heap(&mut self, need: usize) -> *mut u64 {
        let hp = self.hp;
        let end = hp.wrapping_add(need);
        if (end as usize) <= self.hp_end as usize {
            self.hp = end;
            return hp;
        }
        self.alloc_heap_heavy(need, hp)
    }

    /// Commit the old fragment cursor, then put a newly allocated `ErlHeapFragment` in front.
    // Port of `alloc_heap_heavy` in erts/emulator/beam/erl_nif.c:217-237, OTP-29.1.1.
    #[cold]
    fn alloc_heap_heavy(&mut self, need: usize, hp: *mut u64) -> *mut u64 {
        self.hp = hp;
        if let Some(fragment) = self.heap_frag.as_mut() {
            let (mem, _) = fragment.head_bounds();
            let used = (hp as usize - mem as usize) / std::mem::size_of::<u64>();
            fragment.set_head_used(used);
        }

        let fragment = NodeFragment::new_message_buffer_with_extra(need, 200);
        let (mem, alloc_size) = fragment.head_bounds();
        if let Some(head) = self.heap_frag.as_mut() {
            head.prepend(fragment);
        } else {
            self.heap_frag = Some(fragment);
        }
        self.hp = mem.wrapping_add(need);
        self.hp_end = mem.wrapping_add(alloc_size);
        mem
    }
}

impl HeapAlloc for NifEnvHeap {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.alloc_heap(words))
    }

    fn retain_binary(&mut self, _binary: Arc<RefcBinary>) {}

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let head = &mut self.off_heap.first;
        store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        self.off_heap.overhead = self.off_heap.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, _words: u64) {}

    fn update_writable_binary_overhead(
        &mut self,
        _source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        if new_size_bits > old_size_bits {
            let increase = (new_size_bits.div_ceil(8) / 8 - old_size_bits.div_ceil(8) / 8) as u64;
            self.off_heap.overhead = self.off_heap.overhead.wrapping_add(increase);
        }
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.off_heap.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        link_magic_thing(
            &mut self.off_heap.first,
            &mut self.off_heap.overhead,
            thing,
            owner,
        );
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

impl Drop for NifEnvHeap {
    // Port of erts/emulator/beam/erl_nif.c (enif_clear_env), OTP-29.1.1.
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap.first);
    }
}

/// Iterator over the used word ranges of a message heap-fragment chain.
pub(crate) struct NodeFragmentAreas<'a> {
    next: *mut HeapFragment,
    _fragment: PhantomData<&'a NodeFragment>,
}

impl Iterator for NodeFragmentAreas<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let header = self.next;
        if header.is_null() {
            return None;
        }
        self.next = crate::raw::message_fragment_next(header);
        Some((
            crate::raw::message_fragment_mem(header) as usize,
            crate::raw::message_fragment_used_size(header),
        ))
    }
}

/// The inline heap fragment of a node held by its owner: message data is allocated in it.
pub struct FragmentMut<'a> {
    header: NonNull<HeapFragment>,
    _node: PhantomData<&'a mut ()>,
}

impl FragmentMut<'_> {
    fn fragment(&mut self) -> &mut HeapFragment {
        // SAFETY: the view borrows the node exclusively, so the header is live and unshared.
        unsafe { &mut *self.header.as_ptr() }
    }

    /// Words allocated so far (`used_size`).
    pub fn used(&mut self) -> usize {
        self.fragment().used_size
    }

    /// The first word of this fragment's term storage.
    pub(crate) fn as_ptr(&self) -> *mut u64 {
        fragment_words_ptr(self.header)
    }

    /// The used words.
    pub(crate) fn words(&self) -> &[u64] {
        // SAFETY: the view borrows the node; the first `used_size` words were written by
        // allocations of the fragment.
        unsafe {
            let used = (*self.header.as_ptr()).used_size;
            std::slice::from_raw_parts(fragment_words_ptr(self.header), used)
        }
    }

    /// The off-heap owners, for rebasing their chain after the words moved.
    pub(crate) fn owners_mut(&mut self) -> &mut ErlOffHeap {
        &mut self.fragment().off_heap
    }

    pub(crate) fn take_owners(&mut self) -> ErlOffHeap {
        std::mem::take(self.owners_mut())
    }

    /// Transfer the chain's off-heap lists and account for its used words.
    // Port of erts/emulator/beam/erl_message.c:980-995 (erts_save_message_in_proc), OTP-29.1.1.
    pub fn save_in_process(&mut self, heap: &mut crate::ProcessHeap) {
        self.save_fragment_chain(heap);
    }

    pub(crate) fn save_fragment_chain(&mut self, heap: &mut crate::ProcessHeap) -> HeapFrag {
        let mut fragment = HeapFrag::from_ptr(self.header.as_ptr()).expect("live fragment");
        loop {
            let mut view = FragmentMut {
                header: NonNull::new(fragment.as_ptr()).expect("live fragment"),
                _node: PhantomData,
            };
            heap.absorb_message_off_heap(view.take_owners());
            heap.abi.mbuf_sz += fragment.used_size();
            let Some(next) = HeapFrag::from_ptr(fragment.next()) else {
                return fragment;
            };
            fragment = next;
        }
    }

    /// Give up the data after it was copied out: the off-heap owners and virtual binary heap
    /// words go to the receiver, and the fragment is left empty in its node.
    pub(crate) fn take_data(&mut self) -> ErlOffHeap {
        let fragment = self.fragment();
        fragment.used_size = 0;
        std::mem::take(&mut fragment.off_heap)
    }
}

impl HeapAlloc for FragmentMut<'_> {
    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        let header = self.header;
        let fragment = self.fragment();
        if words > fragment.alloc_size - fragment.used_size {
            return None;
        }
        let at = fragment.used_size;
        fragment.used_size += words;
        Some(fragment_words_ptr(header).wrapping_add(at))
    }

    fn retain_binary(&mut self, _binary: Arc<RefcBinary>) {}

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_alloc::raw::OwnedBinaryRef>,
    ) {
        let owners = &mut self.fragment().off_heap;
        let head = &mut owners.first;
        crate::heap::store(bin_ref.wrapping_add(2), *head as u64);
        *head = bin_ref as usize;
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        owners.overhead = owners.overhead.saturating_add(overhead_words);
    }

    fn add_bin_vheap(&mut self, _words: u64) {}

    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        let bin_ref = crate::bits::writable_bin_ref_address(source).unwrap_or(0);
        self.update_writable_binary_overhead_at(source, bin_ref, old_size_bits, new_size_bits);
    }

    fn update_writable_binary_overhead_at(
        &mut self,
        _source: Term,
        _bin_ref: usize,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        // Port of erl_bits.c (`update_wb_overhead`): a fragment has no old generation.
        let increase = if new_size_bits > old_size_bits {
            (new_size_bits.div_ceil(8) / 8 - old_size_bits.div_ceil(8) / 8) as u64
        } else {
            0
        };
        let owners = &mut self.fragment().off_heap;
        owners.overhead = owners.overhead.wrapping_add(increase);
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        link_node_thing(&mut self.fragment().off_heap.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: crate::MagicBin) {
        let owners = &mut self.fragment().off_heap;
        link_magic_thing(&mut owners.first, &mut owners.overhead, thing, owner);
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

/// The data of a message kept apart from its node: a standalone heap (a separately allocated
/// `ErlHeapFragment`, `data.heap_frag`) or the inline fragment of the node it came in.
pub enum MessageHeap {
    Heap(MessageHeapBlock),
    Node(NodeFragment),
}

/// Whether the heap objects in `words` hold a direct pointer that `is_area_pointer` accepts
/// (`any_heap_refs` over a message's inline fragment).
pub fn words_have_heap_reference(words: &[u64], is_area_pointer: impl FnMut(Term) -> bool) -> bool {
    crate::ProcessHeap::words_have_heap_reference(words, is_area_pointer)
}

impl MessageHeap {
    /// Give up the heap-fragment chain.
    pub fn into_fragment(self) -> NodeFragment {
        match self {
            Self::Heap(fragment) => fragment.into_fragment(),
            Self::Node(fragment) => fragment,
        }
    }

    /// The first fragment of the message's data.
    pub fn fragment_mut(&mut self) -> FragmentMut<'_> {
        match self {
            Self::Heap(heap) => heap.fragment.fragment_mut(),
            Self::Node(fragment) => fragment.fragment_mut(),
        }
    }

    /// Words of the message data (`erts_msg_attached_data_size`).
    pub fn message_data_size(&self) -> usize {
        match self {
            Self::Heap(heap) => heap.len(),
            Self::Node(fragment) => fragment.len(),
        }
    }

    /// Words a literal-area check inspects.
    pub fn literal_scan_words(&self) -> usize {
        match self {
            Self::Heap(heap) => heap.len(),
            Self::Node(fragment) => fragment.len(),
        }
    }

    /// Whether the data holds a direct pointer that `is_area_pointer` accepts.
    pub fn has_heap_reference(&self, mut is_area_pointer: impl FnMut(Term) -> bool) -> bool {
        match self {
            Self::Heap(heap) => {
                crate::ProcessHeap::words_have_heap_reference(heap.words(), is_area_pointer)
            }
            Self::Node(fragment) => {
                let mut found = false;
                fragment.for_each_fragment(|words| {
                    found |=
                        crate::ProcessHeap::words_have_heap_reference(words, &mut is_area_pointer);
                });
                found
            }
        }
    }
}

/// Copy references to one retiring literal area, keeping the existing fragment addresses.
/// With no fragment already attached, the caller installs the returned buffer in the message.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_cla), OTP-29.1.1.
pub fn copy_message_literals(
    term: &mut Term,
    first: Option<FragmentMut<'_>>,
    in_area: impl Fn(Term) -> bool,
) -> (usize, usize, Option<NodeFragment>) {
    let first = first.map_or(std::ptr::null_mut(), |fragment| fragment.header.as_ptr());
    let mut scanned = 0;
    let mut size = if in_area(*term) {
        crate::size_object(*term)
    } else {
        0
    };
    let mut last = std::ptr::null_mut();
    let mut current = first;
    while !current.is_null() {
        scanned += crate::raw::message_fragment_used_size(current);
        size += raw::area_literal_size(current, &in_area);
        last = current;
        current = crate::raw::message_fragment_next(current);
    }
    if size == 0 {
        return (scanned, 0, None);
    }
    let mut buffer = NodeFragment::new_message_buffer(size);
    let mut dest = buffer.fragment_mut();
    if in_area(*term) {
        *term = crate::copy_term_infallible(*term, &mut dest);
    }
    current = first;
    while !current.is_null() {
        raw::area_literal_copy(current, &in_area, &mut dest);
        current = crate::raw::message_fragment_next(current);
    }
    debug_assert_eq!(dest.used(), size);
    if last.is_null() {
        (scanned, size, Some(buffer))
    } else {
        crate::raw::message_fragment_set_next(last, buffer.header.as_ptr());
        std::mem::forget(buffer);
        (scanned, size, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TermBuilder, to_owned};
    use similar_asserts::assert_eq;

    #[test]
    fn signal_tag_distinguishes_external_messages_from_non_message_signals() {
        assert!(!sigtag::is_signal(Term::NON_VALUE.word() as usize));
        let term = Term::small(64).unwrap().word() as usize;
        assert_eq!(sigtag::op(term), sigtag::OP_RECV_MARK);
        assert!(!sigtag::is_signal(term));
        let marker = sigtag::make_tag(sigtag::OP_RECV_MARK, sigtag::TYPE_UNDEFINED, 0);
        assert!(sigtag::is_signal(marker));
    }

    /// A value type with a host structure of one word, for the tests.
    #[derive(Debug, PartialEq)]
    struct V(String);

    impl SignalHost for V {
        unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self {
            // SAFETY: the test passes the start of a live `Host`.
            let host = unsafe { header.cast::<Host>().as_ref() };
            V(format!(
                "host {} op {} from {}",
                host.payload,
                sigtag::op(tag),
                host.from.word()
            ))
        }
    }

    impl std::ops::Deref for V {
        type Target = String;
        fn deref(&self) -> &String {
            &self.0
        }
    }

    impl std::ops::DerefMut for V {
        fn deref_mut(&mut self) -> &mut String {
            &mut self.0
        }
    }

    const MSG: usize = sigtag::msg_tag(false);

    #[test]
    fn a_message_is_built_in_its_node_and_kept_as_a_fragment() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut node = OwnedSignal::with_heap_fragment(MSG, V(String::from("value")), 8);
        let term = {
            let mut fragment = node.heap_fragment().expect("inline fragment");
            TermBuilder::new(&mut fragment)
                .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
                .unwrap()
        };
        assert_eq!(node.fragment_words().map(<[u64]>::len), Some(3));
        assert_eq!(node.as_str(), "value");
        let fragment = node.into_fragment().expect("fragment kept");
        assert_eq!(fragment.len(), 3);
        assert_eq!(
            to_owned(term).unwrap(),
            arinsal_etf::OwnedTerm::tuple(vec![
                arinsal_etf::OwnedTerm::Int(1),
                arinsal_etf::OwnedTerm::Int(2),
            ])
        );
        drop(fragment);
        let empty = OwnedSignal::new(MSG, V(String::from("abc")));
        assert_eq!(empty.0, "abc");
        assert!(empty.fragment_words().is_none());
        assert_eq!(empty.into_value(), V(String::from("abc")));
    }

    /// A host structure whose first words are a host node header, with a payload word after.
    #[repr(C)]
    struct Host {
        header: [u64; NODE_HEADER_BYTES / 8],
        from: Term,
        payload: u64,
    }

    #[test]
    fn a_host_node_makes_its_value_when_taken_out() {
        let mut host = Host {
            header: [0; NODE_HEADER_BYTES / 8],
            from: Term::small(5).unwrap(),
            payload: 7,
        };
        let header = NonNull::from(&mut host).cast::<u8>();
        let node = OwnedSignal::<V>::host_node(
            header,
            sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
        );
        assert!(node.is_host());
        assert_eq!(NODE_HEADER_BYTES, 4 * std::mem::size_of::<usize>());
        assert_eq!(sigtag::op(node.tag()), sigtag::OP_MONITOR);
        assert_eq!(
            node.into_value().0,
            format!("host 7 op 3 from {}", Term::small(5).unwrap().word())
        );
    }

    #[test]
    fn a_host_node_read_in_place_is_replaced_by_an_allocated_one() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut host = Host {
            header: [0; NODE_HEADER_BYTES / 8],
            from: Term::small(5).unwrap(),
            payload: 9,
        };
        let header = NonNull::from(&mut host).cast::<u8>();
        let mut node = OwnedSignal::<V>::host_node(
            header,
            sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
        );
        assert_eq!(
            node.as_str(),
            format!("host 9 op 3 from {}", Term::small(5).unwrap().word())
        );
        assert!(!node.is_host());
        node.push('!');
        assert_eq!(
            node.into_value().0,
            format!("host 9 op 3 from {}!", Term::small(5).unwrap().word())
        );
        let dropped = OwnedSignal::<V>::host_node(
            header,
            sigtag::make_tag(sigtag::OP_MONITOR, sigtag::TYPE_MON_PROC, 0),
        );
        drop(dropped);
    }

    #[test]
    fn a_fragment_that_is_full_refuses_more_words() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut node = OwnedSignal::with_heap_fragment(MSG, V(String::new()), 2);
        let mut fragment = node.heap_fragment().expect("inline fragment");
        assert!(fragment.alloc(2).is_some());
        assert!(fragment.alloc(1).is_none());
        assert_eq!(fragment.used(), 2);
    }

    #[test]
    fn an_unused_combined_fragment_releases_its_msg_block() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let node = OwnedSignal::with_heap_fragment(MSG, V(String::new()), 3);
        let (value, fragment) = node.split_fragment();
        assert_eq!(value, V(String::new()));
        assert!(fragment.is_none());
        let replacement = OwnedSignal::new(MSG, value);
        assert!(replacement.fragment_words().is_none());
    }

    #[test]
    fn dropping_an_undelivered_reply_releases_off_heap_refs_in_both_fragments() {
        use crate::{HeapFactory, ProcessHeap, RefcBinary};

        arinsal_alloc::typed::configure(1, 0).unwrap();
        let binary = RefcBinary::new_uninit(128);
        let witness = binary.share().unwrap();
        let mut heap = ProcessHeap::new();
        let mut factory = HeapFactory::selfcontained_message_init(8);
        let older = factory.produce(&mut heap, 8, 0, |builder| {
            builder.refc_bits(&binary, 0, 1024).unwrap()
        });
        let mut reply = factory.produce(&mut heap, 11, 262_144, |builder| {
            let newer = builder.refc_bits(&binary, 0, 1024).unwrap();
            builder.tuple2(older, newer)
        });
        let fragments = factory.trim_and_close(&mut reply);
        assert!(fragments.has_next());
        assert_eq!(witness.ref_count(), Some(4));
        drop(fragments);
        assert_eq!(witness.ref_count(), Some(2));
    }
}
