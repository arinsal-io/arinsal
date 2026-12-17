//! Port of erts/emulator/sys/common/erl_check_io.c (ErtsNifSelectSignalData,
//! prepare_select_msg and erts_io_handle_nif_select), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal,
//! get_exit_signal_data and get_heap_frag_eterm), OTP-29.1.1.
//! Port of erts/emulator/beam/erl_message.h (ErtsMessageRef, ErtsMessage, ErlHeapFragment),
//! and erl_message.c (erts_try_alloc_message_on_heap, erts_cleanup_messages), OTP-29.1.1.

use super::ErlOffHeap;
use super::{
    FragmentMut, HeapFragment, MessageData, MessageHeapBlock, NodeFragment, OwnedSignal,
    SignalNode, sigtag,
};
use crate::monitor_link::Link;
use crate::raw::{
    Uninit, message_fragment_alloc_size, message_fragment_mem, message_fragment_used_size,
    message_fragment_words,
};
use crate::{HeapAlloc, ProcessHeap, Term};
use arinsal_alloc::typed::ErtsAlcType;
use std::cell::Cell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, size_of};
use std::os::fd::RawFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

#[inline(always)]
fn load(address: usize) -> u64 {
    // SAFETY: signal and fragment decoders derive the address of an initialized field
    // of the live node, message fragment or boxed term they are reading.
    unsafe { (address as *const u64).read() }
}

#[inline(always)]
fn store(address: usize, value: u64) {
    // SAFETY: the message builders own their reserved words and signal mutations hold
    // exclusive access to the field through the owning queue or detached signal.
    unsafe { (address as *mut u64).write(value) }
}

impl MessageHeapBlock {
    /// Preserve the partial reply at the next allocation word while auxiliary work yields.
    // Port of erts/emulator/beam/erl_db.c (ets_all_reply), OTP-29.1.1.
    pub fn store_yielded_term(&mut self, term: Term) {
        let (mem, allocated) = self.fragment.head_bounds();
        let used = self.len();
        assert!(used < allocated);
        store(mem.wrapping_add(used).addr(), term.word());
    }

    /// Read the partial reply before the next allocation overwrites its saved word.
    pub fn yielded_term(&self) -> Term {
        let (mem, allocated) = self.fragment.head_bounds();
        let used = self.len();
        assert!(used < allocated);
        Term(load(mem.wrapping_add(used).addr()))
    }
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Clear a local token or the distributed alternative-action fragment's token slot.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (clear_seq_token_altact_msg), OTP-29.1.1.
    pub fn clear_altact_seq_token_of(node: NonNull<SignalNode<T>>) {
        let tag = Self::tag_word(node);
        if sigtag::is_local_altact(tag) {
            clear_altact_seq_token(tag, crate::raw::node_from(node));
        } else if sigtag::is_altact(tag)
            && sigtag::ty(tag) == sigtag::TYPE_DIST
            && sigtag::xtra(tag) & sigtag::ALTACT_TOKEN != 0
        {
            let ix = usize::from(sigtag::xtra(tag) & sigtag::ALTACT_ALIAS != 0);
            store(
                Self::dist_altact_mem(node) + ix * size_of::<Term>(),
                Term::NIL.word(),
            );
        }
    }

    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_altact_msg),
    // OTP-29.1.1.
    pub(super) fn write_dist_altact_words(node: NonNull<SignalNode<T>>, words: &[Term]) {
        let mem = Self::dist_altact_mem(node);
        for (ix, word) in words.iter().enumerate() {
            store(mem + ix * size_of::<Term>(), word.word());
        }
    }

    /// Sender, alias and token of a live distributed alternative-action signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (get_altact_msg_data), OTP-29.1.1.
    pub fn dist_altact_data_of(node: NonNull<SignalNode<T>>) -> (Term, Term, Term) {
        let extra = sigtag::xtra(Self::tag_word(node));
        let mut hp = Self::dist_altact_mem(node);
        let mut next = |present: bool, absent: Term| {
            if !present {
                return absent;
            }
            let word = Term(load(hp));
            hp += size_of::<Term>();
            word
        };
        let sender = next(
            extra & sigtag::ALTACT_PRIO != 0,
            crate::raw::node_from(node),
        );
        let alias = next(extra & sigtag::ALTACT_ALIAS != 0, Term::NIL);
        let token = next(extra & sigtag::ALTACT_TOKEN != 0, Term::NIL);
        (sender, alias, token)
    }
}

impl NodeFragment {
    /// Cover the unused part of the allocated control area with a heap filler.
    // Port of erts/emulator/beam/erl_term.h (erts_write_heap_filler), OTP-29.1.1.
    pub fn write_heap_filler(&mut self, end: usize) {
        let used = message_fragment_used_size(self.header.as_ptr());
        if end > used {
            let words = end - used;
            let filler = self.fragment_mut().alloc_halloc(words);
            crate::raw::write_heap_filler(filler, words);
            // Fragment readers borrow these words as a Rust slice.
            for index in 1..words {
                store(filler.wrapping_add(index).addr(), 0);
            }
        }
    }
}

/// What a signal value type provides to take ownership of a host-overlaid signal.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
// erts_proc_sig_cleanup_non_msg_signal), OTP-29.1.1. erts uses the signal tag to read the
// host structure in place. The VM's signal value reads it at this boundary.
pub trait SignalHost: Sized {
    /// Whether a node of this type without a heap fragment uses the ErtsMessageRef pool.
    const MESSAGE_REF: bool = false;

    /// Take the host structure of `header` and construct its value.
    ///
    /// # Safety
    ///
    /// `header` came from [`OwnedSignal::host_node`] with this tag and has a single owner
    /// transferring it to this call.
    unsafe fn take_host(tag: usize, header: NonNull<u8>) -> Self;
}

// SAFETY: the handle owns its node, including its Send value and any inline fragment.
unsafe impl<T: SignalHost + Send> Send for OwnedSignal<T> {}
// SAFETY: the word owns a message buffer or names the node's own fragment, both Send.
unsafe impl Send for MessageData {}
// SAFETY: the fragment owns its memory exclusively; its words and off-heap owners are Send.
unsafe impl Send for NodeFragment {}

impl<T: SignalHost> OwnedSignal<T> {
    /// Take back ownership of a node a queue held.
    ///
    /// # Safety
    ///
    /// `node` came from [`OwnedSignal::into_raw`] of this type and no other owner is left.
    #[inline]
    pub unsafe fn from_raw(node: NonNull<SignalNode<T>>) -> Self {
        Self {
            node,
            _value: PhantomData,
        }
    }

    /// The used words of the inline heap fragment.
    #[inline]
    pub fn fragment_words(&self) -> Option<&[u64]> {
        let header = self.header()?;
        Some(message_fragment_words(header.as_ptr()))
    }

    /// [`OwnedSignal::fragment_words`] of a node a queue holds.
    ///
    /// # Safety
    ///
    /// `node` is a live node of this type, not written while the returned words are in use.
    pub unsafe fn fragment_words_of<'a>(node: NonNull<SignalNode<T>>) -> Option<&'a [u64]> {
        let handle = ManuallyDrop::new(Self {
            node,
            _value: PhantomData,
        });
        let header = handle.header()?;
        Some(message_fragment_words(header.as_ptr()))
    }

    /// The off-heap overhead the inline fragment adds to a receiver (`off_heap.overhead`
    /// plus the virtual binary heap words).
    #[inline]
    pub fn fragment_bin_vheap(&self) -> u64 {
        // SAFETY: the handle borrows the node, so its inline fragment is live.
        self.header()
            .map_or(0, |header| unsafe { (*header.as_ptr()).off_heap.overhead })
    }

    /// Take the host structure out of a node removed from the queue.
    ///
    /// # Safety
    ///
    /// The node must be owned and valid for exactly one call to `T::take_host`.
    unsafe fn take_host(node: NonNull<SignalNode<T>>) -> T {
        let tag = Self::tag_word(node);
        // SAFETY: the caller transfers the live host node initialized with this tag.
        unsafe { T::take_host(tag, node.cast()) }
    }

    /// Give a host-overlaid node the allocated storage of an ordinary one, for a reader that
    /// needs the value in place. The structure of the node now belongs to the value.
    pub(super) fn realise(&mut self) {
        if !self.is_host() {
            return;
        }
        let tag = sigtag::with_host(self.tag(), false);
        // SAFETY: the owner holds a host node and replaces it with the realised signal.
        let value = unsafe { Self::take_host(self.node) };
        let block = Self::new(tag, value);
        self.node = block.into_raw();
    }

    /// Move the signal out and keep the inline fragment, if any, as a fragment of its own.
    // Port of erts/emulator/beam/erl_message.h (erts_shrink_message), OTP-29.1.1.
    pub fn split_fragment(self) -> (T, Option<NodeFragment>) {
        if self.is_host() {
            let node = self.into_raw();
            // SAFETY: ownership of the host node is transferred from self to the result.
            return (unsafe { Self::take_host(node) }, None);
        }
        assert!(
            sigtag::has_value(self.tag()),
            "a value-carrying signal node"
        );
        let value = crate::raw::node_take_value(self.node);
        (value, self.release_node())
    }
}

impl<T: SignalHost> Drop for OwnedSignal<T> {
    /// `erts_cleanup_messages` of one node.
    fn drop(&mut self) {
        let header = self.header();
        if sigtag::is_host(Self::tag_word(self.node)) {
            // SAFETY: the destructor consumes the owned host node once.
            drop(unsafe { Self::take_host(self.node) });
            return;
        }
        let node = self.node;
        let tag = Self::tag_word(node);
        if !sigtag::is_signal(tag) {
            super::erts_cleanup_message(node);
        } else if sigtag::has_value(tag) {
            crate::raw::node_drop_value(node);
        } else if sigtag::is_gen_exit(tag) {
            // erts_proc_sig_cleanup_non_msg_signal: an undecoded ErtsDistExternal goes
            // with its exit signal.
            let header = header.expect("GEN_EXIT has a fragment");
            if gen_exit_is_external(header) {
                free_exit_dist_ext(header, tag);
            }
        } else if sigtag::is_dist_altact(tag) {
            // get_external_non_msg_signal: ErtsDistExternal is in sig->hfrag or its next.
            let header = Self::dist_altact_header(node);
            let hfrag = if sigtag::ty(tag) == sigtag::TYPE_DIST {
                header
            } else {
                crate::raw::message_fragment_next(header)
            };
            crate::raw::dist_ext::free_dist_ext_copy(
                NonNull::new(hfrag).expect("the dist ext buffer"),
            );
        } else if sigtag::is_dist_spawn_reply(tag) {
            if let Some(link) = Self::take_dist_spawn_reply_link_of(node) {
                let deleted = link.dist_delete_other();
                link.release_external(deleted);
            }
        } else if sigtag::ty(tag) == sigtag::TYPE_HEAP_FRAG {
            // The last two elements of the local ALTACT signal's info tuple name its fragment.
            drop(altact_heap_frag(crate::raw::node_from(node)));
        }
        if let Some(header) = header {
            drop(NodeFragment {
                memory: node.cast(),
                header,
            });
        } else {
            Self::free_node(node);
        }
    }
}

impl MessageData {
    /// The used words of the attached heap fragment.
    pub fn heap_frag_words(&self) -> Option<&[u64]> {
        let header = self.header()?;
        Some(message_fragment_words(header.as_ptr()))
    }
}

impl FragmentMut<'_> {
    pub(super) fn fragment(&mut self) -> &mut HeapFragment {
        // SAFETY: this view borrows the live fragment exclusively.
        unsafe { &mut *self.header.as_ptr() }
    }

    /// The used words.
    pub(crate) fn words(&self) -> &[u64] {
        message_fragment_words(self.header.as_ptr())
    }
}

// Port of erts/emulator/beam/erl_message.h (ErtsHeapFactory.mode), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(super) enum HeapFactoryMode {
    Closed,
    Halloc,
    Message,
    HeapFrags,
    Static,
    Tmp,
}

/// `ErtsHeapFactory` keeps the heap cursor and the allocation state needed for rollback.
// Port of erts/emulator/beam/erl_message.h (ErtsHeapFactory), OTP-29.1.1.
#[repr(C)]
pub struct HeapFactory {
    pub(super) mode: HeapFactoryMode,
    pub(super) p: *mut ProcessHeap,
    pub(super) hp_start: *mut u64,
    pub(super) original_htop: *mut u64,
    pub(super) hp: *mut u64,
    pub(super) hp_end: *mut u64,
    pub(super) message: *mut ErtsMessageRef,
    pub(super) heap_frags: *mut HeapFragment,
    pub(super) heap_frags_saved: *mut HeapFragment,
    pub(super) heap_frags_saved_used: usize,
    pub(super) off_heap: *mut ErlOffHeap,
    pub(super) off_heap_saved: ErlOffHeap,
    pub(super) alloc_type: u32,
}

const _: () = {
    assert!(size_of::<HeapFactory>() == 112);
    assert!(std::mem::offset_of!(HeapFactory, hp) == 32);
    assert!(std::mem::offset_of!(HeapFactory, alloc_type) == 104);
};

impl HeapFactory {
    /// Build a message in a block `HAlloc`ed on `heap`, then `HRelease` its unused tail.
    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap,
    // erts_factory_static_init and erts_factory_close), OTP-29.1.1.
    pub fn with_process_heap<R>(
        heap: &mut ProcessHeap,
        words: usize,
        build: impl FnOnce(&mut HeapFactory) -> R,
    ) -> R {
        let hp = heap.alloc_halloc(words);
        // SAFETY: HAlloc reserved the entire block on this heap.
        unsafe { Self::with_process_heap_at(heap, hp, words, build) }
    }

    /// Build a message in a block reserved by `erts_try_alloc_message_on_heap`: a
    /// `FACTORY_STATIC` factory over `[hp, hp + words)` linking onto the process' off-heap
    /// list; the unused tail is `HRelease`d after the build.
    ///
    /// # Safety
    /// `hp` must be the start of the newest `words`-word reservation on `heap`.
    // Port of erts/emulator/beam/erl_message.c:622 (erts_try_alloc_message_on_heap) and
    // erts_factory_static_init, OTP-29.1.1.
    pub unsafe fn with_process_heap_at<R>(
        heap: &mut ProcessHeap,
        hp: *mut u64,
        words: usize,
        build: impl FnOnce(&mut HeapFactory) -> R,
    ) -> R {
        let mut factory = Self::static_init(hp, words, &mut heap.abi.off_heap);
        let result = build(&mut factory);
        let (end, used_end) = (factory.hp_end, factory.hp);
        factory.erts_factory_close();
        heap.hrelease(end, used_end);
        result
    }

    /// Build a factory message on MAIN: a `FACTORY_HALLOC` factory whose block is the
    /// `words`-word reservation at `hp`, closed on success and undone on failure.
    ///
    /// # Safety
    /// `hp` must be the start of the newest `words`-word reservation on the young heap.
    // Port of erts/emulator/beam/erl_message.c:1221,1376 (erts_factory_message_create,
    // erts_reserve_heap__, FACTORY_HALLOC), OTP-29.1.1.
    pub unsafe fn with_process_factory<R>(
        heap: &mut ProcessHeap,
        hp: *mut u64,
        words: usize,
        build: impl FnOnce(&mut HeapFactory) -> Option<R>,
    ) -> Option<R> {
        let mark = heap.factory_mark_at(hp);
        let mut factory = Self::halloc(heap, mark, hp, hp, hp.wrapping_add(words));
        let result = build(&mut factory);
        if result.is_some() {
            factory.erts_factory_close();
        } else {
            factory.erts_factory_undo();
        }
        result
    }

    /// Build a message of `sz == 0` words: `*hpp = NULL`, `*ohpp = NULL`, so only immediates
    /// and literals are built.
    // Port of erts/emulator/beam/erl_message.c:678-681 (erts_try_alloc_message_on_heap,
    // in_message_fragment with `!sz`), OTP-29.1.1.
    pub fn without_heap<R>(build: impl FnOnce(&mut HeapFactory) -> R) -> R {
        let mut off_heap = ErlOffHeap::default();
        let mut factory = Self::static_init(std::ptr::null_mut(), 0, &mut off_heap);
        let result = build(&mut factory);
        debug_assert!(
            factory.hp.is_null(),
            "a message of no words built on the heap"
        );
        result
    }
}

impl FragmentMut<'_> {
    /// Build in the remaining words of the fragment and publish the final cursor as `used_size`.
    // Port of erts/emulator/beam/erl_message.c (erts_try_alloc_message_on_heap,
    // erts_factory_static_init over the fragment, erts_factory_trim_and_close), OTP-29.1.1.
    pub fn build_message_heap<R>(&mut self, build: impl FnOnce(&mut HeapFactory) -> R) -> R {
        let start = self.as_ptr();
        let fragment = self.fragment();
        let mut factory = HeapFactory::static_init(
            start.wrapping_add(fragment.used_size),
            fragment.alloc_size - fragment.used_size,
            &mut fragment.off_heap,
        );
        let result = build(&mut factory);
        fragment.used_size = (factory.hp.addr() - start.addr()) / size_of::<u64>();
        factory.erts_factory_close();
        result
    }
}

impl HeapFactory {
    /// The cursor of a process factory reserved up front by the builder.
    ///
    /// # Safety
    /// The process must still own the reservation. Writes and cursor advances must fit
    /// in its unused tail.
    // Port of erts/emulator/beam/erl_message.h (ErtsHeapFactory.hp), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn hp_mut(&mut self) -> &mut *mut u64 {
        &mut self.hp
    }

    /// Advance the cursor within the block from `erts_factory_proc_prealloc_init`.
    ///
    /// # Safety
    /// The process must still own the reservation, with at least `words` unused words.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result,
    // do_split_global_result), OTP-29.1.1.
    #[inline(always)]
    pub unsafe fn take_preallocated(&mut self, words: usize) -> Uninit<'_> {
        let hp = self.hp;
        self.hp = hp.wrapping_add(words);
        Uninit::from_allocation(self, hp, words)
    }

    /// An inactive factory, before a search enters its result phase.
    pub(super) const CLOSED: Self = Self {
        mode: HeapFactoryMode::Closed,
        p: std::ptr::null_mut(),
        hp_start: std::ptr::null_mut(),
        original_htop: std::ptr::null_mut(),
        hp: std::ptr::null_mut(),
        hp_end: std::ptr::null_mut(),
        message: std::ptr::null_mut(),
        heap_frags: std::ptr::null_mut(),
        heap_frags_saved: std::ptr::null_mut(),
        heap_frags_saved_used: 0,
        off_heap: std::ptr::null_mut(),
        off_heap_saved: ErlOffHeap {
            first: 0,
            overhead: 0,
        },
        alloc_type: 0,
    };

    /// Initialize a factory over the standalone buffer for a message under construction.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_heap_frag_init), OTP-29.1.1.
    pub fn selfcontained_message_init(reserve: usize) -> Self {
        Self::from_fragments(None, None, Some(NodeFragment::new_message_buffer(reserve)))
    }

    // Port of erts/emulator/beam/erl_message.c (erts_factory_selfcontained_message_init,
    // erts_factory_heap_frag_init), OTP-29.1.1.
    fn from_fragments(
        message: Option<NonNull<ErtsMessageRef>>,
        inline: Option<NonNull<HeapFragment>>,
        fragments: Option<NodeFragment>,
    ) -> Self {
        let current = inline.or_else(|| fragments.as_ref().map(|frag| frag.header));
        let mut factory = Self::CLOSED;
        factory.mode = if message.is_some() {
            HeapFactoryMode::Message
        } else {
            HeapFactoryMode::HeapFrags
        };
        if let Some(header) = current {
            factory.hp_start = message_fragment_mem(header.as_ptr());
            factory.hp = factory.hp_start;
            factory.hp_end = factory
                .hp
                .wrapping_add(message_fragment_alloc_size(header.as_ptr()));
            factory.set_fragment_off_heap(header);
        }
        factory.message = message.map_or(std::ptr::null_mut(), NonNull::as_ptr);
        factory.heap_frags = fragments.map_or(std::ptr::null_mut(), |frag| {
            into_message_buffer(frag).as_ptr()
        });
        factory.alloc_type = ErtsAlcType::HEAP_FRAG.number();
        factory
    }

    fn set_fragment_off_heap(&mut self, header: NonNull<HeapFragment>) {
        // SAFETY: the factory has exclusive access to this live fragment.
        self.off_heap = unsafe { std::ptr::addr_of_mut!((*header.as_ptr()).off_heap) };
        // SAFETY: the fragment's off-heap list was initialized before entering the factory.
        self.off_heap_saved = unsafe { self.off_heap.read() };
    }

    /// `erts_factory_static_init(factory, hp, size, off_heap)`: one block of the caller that
    /// must suffice; nothing is ever allocated.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_static_init), OTP-29.1.1.
    pub fn static_init(hp: *mut u64, size: usize, off_heap: &mut ErlOffHeap) -> Self {
        Self {
            mode: HeapFactoryMode::Static,
            hp_start: hp,
            hp,
            hp_end: hp.wrapping_add(size),
            off_heap_saved: *off_heap,
            off_heap: std::ptr::from_mut(off_heap),
            ..Self::CLOSED
        }
    }

    /// `erts_factory_tmp_init(factory, hp, size, atype)`: a block of the caller, then
    /// `atype` heap fragments; the off-heap list is the factory's own `off_heap_saved`.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_tmp_init), OTP-29.1.1.
    pub fn tmp_init(hp: *mut u64, size: usize, alloc_type: ErtsAlcType) -> Self {
        Self {
            mode: HeapFactoryMode::Tmp,
            hp_start: hp,
            hp,
            hp_end: hp.wrapping_add(size),
            alloc_type: alloc_type.number(),
            ..Self::CLOSED
        }
    }

    /// `erts_factory_heap_frag_init(&factory, new_literal_fragment(size))` with
    /// `factory.alloc_type = ERTS_ALC_T_PREPARED_CODE`.
    // Port of erts/emulator/beam/beam_file.c (new_literal_fragment,
    // parse_decompressed_literals) and erl_message.c (erts_factory_heap_frag_init), OTP-29.1.1.
    pub fn literal_fragment_init(size: usize) -> Self {
        let alloc_type = ErtsAlcType::PREPARED_CODE;
        // `ERTS_INIT_HEAP_FRAG(bp, size, size)`.
        let bp = crate::raw::heap_frag::HeapFrag::new_tmp_buffer(size, size, alloc_type);
        let mut factory = Self::CLOSED;
        factory.mode = HeapFactoryMode::HeapFrags;
        factory.hp_start = bp.mem();
        factory.hp = factory.hp_start;
        factory.hp_end = factory.hp.wrapping_add(size);
        factory.set_fragment_off_heap(NonNull::new(bp.as_ptr()).expect("new heap fragment"));
        factory.heap_frags = bp.as_ptr();
        factory.alloc_type = alloc_type.number();
        factory
    }

    /// `erts_factory_close(&factory)`, then `factory.heap_frags` of a
    /// [`Self::literal_fragment_init`] factory.
    // Port of erts/emulator/beam/beam_file.c (parse_decompressed_literals), OTP-29.1.1.
    pub fn close_literal_fragments(&mut self) -> crate::LiteralFragments {
        debug_assert!(self.mode == HeapFactoryMode::HeapFrags);
        debug_assert_eq!(self.alloc_type, ErtsAlcType::PREPARED_CODE.number());
        self.erts_factory_close();
        crate::LiteralFragments::from_head(std::mem::replace(
            &mut self.heap_frags,
            std::ptr::null_mut(),
        ))
    }

    /// `factory->off_heap`. erts points a `FACTORY_TMP` factory's `off_heap` at its own
    /// `off_heap_saved`; a Rust value moves, so that mode reads the field directly.
    // Port of erts/emulator/beam/erl_message.h (ErtsHeapFactory.off_heap), OTP-29.1.1.
    #[inline]
    pub(super) fn off_heap_list(&mut self) -> &mut ErlOffHeap {
        if self.mode == HeapFactoryMode::Tmp {
            return &mut self.off_heap_saved;
        }
        assert!(!self.off_heap.is_null());
        // SAFETY: `off_heap` names the list of the process or fragment the factory builds on,
        // which the factory's caller keeps alive and does not touch while it builds.
        unsafe { &mut *self.off_heap }
    }

    /// `factory->alloc_type`.
    fn alloc_type(&self) -> ErtsAlcType {
        ErtsAlcType::from_number(self.alloc_type).expect("factory allocation type")
    }

    /// `factory->p` of a `FACTORY_HALLOC` factory.
    fn process(&mut self) -> &mut ProcessHeap {
        assert!(self.mode == HeapFactoryMode::Halloc && !self.p.is_null());
        // SAFETY: a FACTORY_HALLOC factory's `p` is the process heap it was initialized on;
        // the process does not move, and the factory's caller runs on that process and does
        // not borrow its heap elsewhere while the factory produces.
        unsafe { &mut *self.p }
    }

    /// `erts_reserve_heap__`: the overflow arm of `erts_produce_heap`.
    // Port of erts/emulator/beam/erl_message.c (erts_reserve_heap__), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(super) fn reserve_heap__(&mut self, need: usize, xtra: usize) {
        match self.mode {
            HeapFactoryMode::Halloc => {
                let (hp_end, hp) = (self.hp_end, self.hp);
                let p = self.process();
                p.hrelease(hp_end, hp);
                let hp = p.alloc_halloc_with_extra(need, xtra);
                self.hp = hp;
                self.hp_end = hp.wrapping_add(need);
            }
            HeapFactoryMode::Message | HeapFactoryMode::HeapFrags | HeapFactoryMode::Tmp => {
                (self.hp, self.hp_end) = self.reserve(self.hp, need, xtra);
            }
            HeapFactoryMode::Static | HeapFactoryMode::Closed => {
                panic!("Invalid factory mode {}", self.mode as i32)
            }
        }
    }

    /// `erts_factory_close`.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_close), OTP-29.1.1.
    pub fn erts_factory_close(&mut self) {
        match self.mode {
            HeapFactoryMode::Halloc => {
                let (hp_end, hp) = (self.hp_end, self.hp);
                self.process().hrelease(hp_end, hp);
            }
            // The fragments stay in `heap_frags` for the owner of the message or buffer.
            HeapFactoryMode::Message | HeapFactoryMode::HeapFrags => {
                self.commit(self.hp);
            }
            HeapFactoryMode::Tmp => self.erts_factory_undo(),
            HeapFactoryMode::Static | HeapFactoryMode::Closed => {}
        }
        self.mode = HeapFactoryMode::Closed;
    }

    /// `erts_factory_undo`: drop everything the factory produced since its init.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_undo), OTP-29.1.1.
    pub fn erts_factory_undo(&mut self) {
        match self.mode {
            HeapFactoryMode::Halloc => {
                let p = std::ptr::from_mut(self.process());
                // SAFETY: as in `process`; the mark only reads the factory's saved fields.
                let heap = unsafe { &mut *p };
                let mark = self.undo_mark(heap);
                heap.factory_undo(mark);
            }
            HeapFactoryMode::Static => {
                let saved = self.off_heap_saved;
                super::heap_factory::undo_off_heap(self.off_heap_list(), saved);
            }
            HeapFactoryMode::Message => self.clear_fragments(),
            HeapFactoryMode::Tmp | HeapFactoryMode::HeapFrags => {
                let ohp = self.off_heap_list();
                crate::gc::release_off_heap_chain(ohp.first);
                ohp.first = 0;
                let alloc_type = self.alloc_type();
                let mut bp = std::mem::replace(&mut self.heap_frags, std::ptr::null_mut());
                while let Some(frag) = crate::raw::heap_frag::HeapFrag::from_ptr(bp) {
                    bp = frag.next();
                    debug_assert!(!frag.has_off_heap());
                    frag.free_tmp_buffer(alloc_type);
                }
            }
            HeapFactoryMode::Closed => {}
        }
        self.mode = HeapFactoryMode::Closed;
    }

    fn off_heap_fragment(&self) -> Option<NonNull<HeapFragment>> {
        let off_heap = NonNull::new(self.off_heap)?;
        NonNull::new(
            off_heap
                .as_ptr()
                .cast::<u8>()
                .wrapping_sub(std::mem::offset_of!(HeapFragment, off_heap))
                .cast(),
        )
    }

    fn take_fragments(&mut self) -> Option<NodeFragment> {
        let header = NonNull::new(std::mem::replace(
            &mut self.heap_frags,
            std::ptr::null_mut(),
        ))?;
        // SAFETY: the factory exclusively owns the standalone buffer chain until close.
        Some(unsafe { from_message_buffer(header) })
    }

    pub(super) fn clear_fragments(&mut self) {
        if matches!(
            self.mode,
            HeapFactoryMode::Message | HeapFactoryMode::HeapFrags
        ) {
            drop(self.take_fragments());
            self.mode = HeapFactoryMode::Closed;
        }
    }

    fn current(&self) -> Option<NonNull<HeapFragment>> {
        NonNull::new(self.heap_frags).or_else(|| self.off_heap_fragment())
    }

    fn commit(&self, hp: *mut u64) -> usize {
        let Some(header) = self.current() else {
            return 0;
        };
        let start = message_fragment_mem(header.as_ptr());
        let used = (hp.addr() - start.addr()) / size_of::<u64>();
        crate::raw::message_fragment_set_used_size(header.as_ptr(), used);
        used
    }

    // Port of erts/emulator/beam/erl_message.c (erts_reserve_heap__, FACTORY_MESSAGE,
    // FACTORY_HEAP_FRAGS and FACTORY_TMP), OTP-29.1.1.
    fn reserve(&mut self, hp: *mut u64, need: usize, extra: usize) -> (*mut u64, *mut u64) {
        let alloc_type = self.alloc_type();
        let mut replace_oh = self.mode != HeapFactoryMode::Tmp && self.current().is_none();
        if self.commit(hp) == 0
            && let Some(head) = NonNull::new(self.heap_frags)
        {
            replace_oh = self.off_heap_fragment() == Some(head);
            self.heap_frags = crate::raw::message_fragment_next(head.as_ptr());
            let bp = crate::raw::heap_frag::HeapFrag::from_ptr(head.as_ptr())
                .expect("non-null fragment");
            debug_assert!(!bp.has_off_heap());
            bp.free_tmp_buffer(alloc_type);
        }
        let size = need + extra;
        let bp = crate::raw::heap_frag::HeapFrag::new_tmp_buffer(size, size, alloc_type);
        let header = NonNull::new(bp.as_ptr()).expect("new heap fragment");
        if replace_oh {
            self.set_fragment_off_heap(header);
        }
        bp.set_next(self.heap_frags);
        self.heap_frags = bp.as_ptr();
        (bp.mem(), bp.mem().wrapping_add(size))
    }

    /// Run `build` on the factory, then `erts_factory_close`: the cursor goes to the current
    /// fragment's `used_size`. A build that ran `erts_factory_undo` (a failed `dec_term`) left
    /// the factory closed with no fragments.
    fn build<R>(&mut self, build: impl FnOnce(&mut HeapFactory) -> R) -> R {
        let result = build(self);
        self.erts_factory_close();
        result
    }

    pub(super) fn produce_message(
        &mut self,
        words: usize,
        extra: usize,
    ) -> (*mut u64, FragmentMut<'_>) {
        if words > (self.hp_end.addr() - self.hp.addr()) / size_of::<u64>() {
            (self.hp, self.hp_end) = self.reserve(self.hp, words, extra);
        }
        let start = self.hp;
        self.hp = start.wrapping_add(words);
        let owners = FragmentMut {
            header: self
                .off_heap_fragment()
                .expect("message factory has a fragment"),
            _node: PhantomData,
        };
        (start, owners)
    }

    /// Close a standalone buffer and rebase its root if trimming moves its only fragment.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_trim_and_close), OTP-29.1.1.
    pub fn trim_and_close(mut self, root: &mut Term) -> NodeFragment {
        assert!(self.mode == HeapFactoryMode::HeapFrags);
        self.commit(self.hp);
        let mut fragments = self.take_fragments().expect("standalone message factory");
        if !fragments.has_next() {
            resize_message_buffer(&mut fragments, root);
        }
        fragments
    }
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Build on `ErtsHeapFactory`'s message backing, linking any additional fragments on close.
    // Port of erts/emulator/beam/erl_message.c:1221,1445 (erts_factory_message_create,
    // erts_factory_close, FACTORY_MESSAGE), OTP-29.1.1.
    pub fn build_message_factory<R>(&mut self, build: impl FnOnce(&mut HeapFactory) -> R) -> R {
        let inline = self.header();
        let mut factory = HeapFactory::from_fragments(
            Some(self.as_ptr().cast()),
            inline,
            self.message_words_mut().take_heap_frag(),
        );
        let result = factory.build(build);
        if let Some(fragments) = factory.take_fragments() {
            if let Some(header) = inline {
                crate::raw::message_fragment_set_next(
                    header.as_ptr(),
                    into_message_buffer(fragments).as_ptr(),
                );
            } else {
                self.message_words_mut().data = Some(super::MessageData::heap_frag(fragments));
            }
        }
        result
    }
}

impl NodeFragment {
    /// Build on a standalone fragment with an `ErtsHeapFactory` in `FACTORY_HEAP_FRAGS` mode:
    /// an allocation past `bp` chains a newer fragment in front of it. Returns the build result
    /// and `factory.heap_frags` as `erts_factory_close` leaves it, newest first, `bp` last
    /// unless it was freed for holding nothing; `None` when the build ran `erts_factory_undo`.
    /// Dropping the chain is `erts_factory_undo`.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_heap_frag_init, erts_reserve_heap__
    // and erts_factory_close, FACTORY_HEAP_FRAGS), OTP-29.1.1.
    pub fn heap_frag_factory<R>(
        self,
        build: impl FnOnce(&mut HeapFactory) -> R,
    ) -> (R, Option<NodeFragment>) {
        debug_assert!(self.is_message_buffer() && !self.has_next());
        let mut factory = HeapFactory::from_fragments(None, None, Some(self));
        let result = factory.build(build);
        (result, factory.take_fragments())
    }

    /// [`Self::heap_frag_factory`] over a buffer its owner keeps and whose factory is never
    /// closed: `used_size` of the buffer follows the factory cursor, and a fragment chained
    /// past the buffer is never freed.
    // Port of erts/emulator/beam/dist.c (erts_net_message, a completed sequence:
    // `ede_hfrag = &seq->hfrag` and no erts_factory_close), OTP-29.1.1.
    pub(crate) fn unclosed_heap_frag_factory<R>(
        &mut self,
        build: impl FnOnce(&mut HeapFactory) -> R,
    ) -> R {
        let mut factory = HeapFactory::from_fragments(None, Some(self.header), None);
        let result = factory.build(build);
        std::mem::forget(factory.take_fragments());
        result
    }

    /// `last->next = older`: put this chain in front of `older`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
    pub(super) fn append(&mut self, older: NodeFragment) {
        crate::raw::message_fragment_set_next(
            last_fragment(self.header.as_ptr()),
            into_message_buffer(older).as_ptr(),
        );
    }
}

/// The oldest fragment of the chain at `header`.
fn last_fragment(mut header: *mut HeapFragment) -> *mut HeapFragment {
    loop {
        let next = crate::raw::message_fragment_next(header);
        if next.is_null() {
            return header;
        }
        header = next;
    }
}

// SAFETY: mutable access to the factory is required to produce heap or release its fragments.
// Shared references expose neither its unfinished words nor the off-heap cursor.
unsafe impl Sync for HeapFactory {}
// SAFETY: a retained factory owns its standalone fragments. The inline variant is confined
// to `build_message_factory` while it exclusively borrows the unqueued message.
unsafe impl Send for HeapFactory {}

impl Drop for HeapFactory {
    fn drop(&mut self) {
        if self.mode == HeapFactoryMode::Tmp {
            self.erts_factory_undo();
        } else {
            self.clear_fragments();
        }
    }
}

/// Byte offset of `ErlHeapFragment.mem`.
pub const HFRAG_MEM_OFFSET: usize = crate::raw::heap_frag::HEAP_FRAG_MEM_OFFSET;

/// Transfer the message buffer to an owner that embeds the heap-fragment header.
// Port of erts/emulator/beam/erl_message.c (new_message_buffer), OTP-29.1.1.
pub fn into_message_buffer(fragment: NodeFragment) -> NonNull<HeapFragment> {
    assert!(fragment.is_message_buffer());
    let header = fragment.header;
    std::mem::forget(fragment);
    header
}

/// Take ownership of a heap fragment beginning at `header`.
///
/// # Safety
///
/// The caller owns the live message buffer previously transferred by
/// [`into_message_buffer`].
// Port of erts/emulator/beam/erl_message.c (free_message_buffer), OTP-29.1.1.
pub unsafe fn from_message_buffer(header: NonNull<HeapFragment>) -> NodeFragment {
    NodeFragment {
        memory: header.cast(),
        header,
    }
}

/// Initialize an `ErlHeapFragment` that occupies trailing storage in a signal.
///
/// # Safety
///
/// The caller owns an unpublished block covering the header and `words` additional words.
// Port of erts/emulator/beam/erl_message.h (ERTS_INIT_HEAP_FRAG), OTP-29.1.1.
pub unsafe fn init_inline_message_fragment<'a>(
    header: NonNull<HeapFragment>,
    words: usize,
) -> FragmentMut<'a> {
    // SAFETY: the caller provided aligned, writable storage for the header.
    unsafe {
        header.as_ptr().write(HeapFragment {
            next: std::ptr::null_mut(),
            off_heap: Default::default(),
            alloc_size: words,
            used_size: 0,
            mem: [],
        });
    }
    FragmentMut {
        header,
        _node: std::marker::PhantomData,
    }
}

/// Release a signal's embedded fragment's off-heap owners before freeing the signal.
///
/// # Safety
///
/// The caller uniquely owns the initialized fragment and will release the enclosing allocation.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (destroy_process_info_sig), OTP-29.1.1.
pub unsafe fn cleanup_inline_message_fragment(header: NonNull<HeapFragment>) {
    // SAFETY: the caller owns the initialized fragment.
    let off_heap = unsafe { header.as_ref() }.off_heap.first;
    // SAFETY: the caller owns the fragment's linked off-heap list.
    unsafe { crate::raw::cleanup_off_heap(off_heap) };
}

/// Prefix shared by standalone message references and combined messages.
// Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_REF_FIELDS__), OTP-29.1.1.
#[repr(C)]
pub struct ErtsMessageRef {
    next: Option<NonNull<ErtsMessageRef>>,
    data: *mut HeapFragment,
    m: [Term; 3],
}

/// The prefix and heap fragment allocated together by `erts_alloc_message(sz, &hp)`.
// Port of erts/emulator/beam/erl_message.h (struct erl_mesg), OTP-29.1.1.
#[repr(C)]
struct ErtsMessage {
    reference: ErtsMessageRef,
    hfrag: HeapFragment,
}

impl ErtsMessageRef {
    /// `ERL_MESSAGE_TERM`, which overlays `ErtsSignalCommon.tag`.
    pub const TERM_OFFSET: usize = std::mem::offset_of!(Self, m);
    /// `ERL_MESSAGE_TOKEN`.
    pub const TOKEN_OFFSET: usize = Self::TERM_OFFSET + size_of::<Term>();
    /// `ERL_MESSAGE_FROM`.
    pub const FROM_OFFSET: usize = Self::TOKEN_OFFSET + size_of::<Term>();
    /// `ErtsMessage.data`, which overlays `ErtsSignalCommon.specific`.
    pub const DATA_OFFSET: usize = std::mem::offset_of!(Self, data);
    /// `ErtsMessage.hfrag`, present only for a combined message allocation.
    pub const HFRAG_OFFSET: usize = std::mem::offset_of!(ErtsMessage, hfrag);
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[MSG_REF] = sizeof(ErtsMessageRef).
const _: () = assert!(ErtsMessageRef::HFRAG_OFFSET == arinsal_alloc::typed::MSG_REF_SIZE);

/// An `ErtsMessage **`: a queue head or the `next` word of a node, the slot that links to a
/// signal. Only this module builds one, from a live node (`next_field`, `specific`) or from a
/// queue head it is handed by reference, so `load_next`/`store_next` stay safe under the
/// node contract below; NULL (`InqField::NULL`) is never dereferenced.
// Port of erts/emulator/beam/erl_message.h (`ErtsMessage **last`, `ErtsMessage **save`,
// `ErtsMsgQNMSigs`), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InqField(*mut Option<NonNull<ErtsMessageRef>>);

impl InqField {
    /// `NULL`.
    pub const NULL: Self = Self(std::ptr::null_mut());

    /// The field of a queue head the queue reaches through a shared reference (`&q->first`).
    #[inline(always)]
    pub const fn cell(head: &std::cell::UnsafeCell<Option<NonNull<ErtsMessageRef>>>) -> Self {
        Self(head.get())
    }

    /// The field of a queue head (`&q->first`, `&q->cont`).
    #[inline(always)]
    pub fn head(head: &mut Option<NonNull<ErtsMessageRef>>) -> Self {
        Self(head)
    }

    /// The node whose `next` word this is (`(ErtsMessage *) last`: `next` is a node's first
    /// word); meaningful only for a field that is not a queue head.
    #[inline(always)]
    pub fn owner_node(self) -> Option<NonNull<ErtsMessageRef>> {
        NonNull::new(self.0.cast())
    }

    /// Whether this is `NULL`.
    #[inline(always)]
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// Whether this is the field of `head` (`q->last == &q->first`).
    #[inline(always)]
    pub fn is_head(self, head: &Option<NonNull<ErtsMessageRef>>) -> bool {
        std::ptr::eq(self.0, head)
    }
}

impl std::fmt::Debug for InqField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:p}", self.0)
    }
}

/// The queue words of a linked `ErtsMessage *`: `next`, the `specific`/`data` overlay, the
/// `tag`/`m[0]` overlay, and `ErtsNonMsgSignal.mlenoffs`/`m[1]` of a non-message signal. The
/// signal queues link and walk nodes through these words only; what follows them is read by
/// the handler of the node's tag.
///
/// Contract of every accessor: `node` is a live node of a queue or an owned handle, and a
/// writer has exclusive use of the word it writes.
// Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_REF_FIELDS__) and
// erl_proc_sig_queue.h (ErtsSignalCommon, ErtsNonMsgSignal), OTP-29.1.1.
impl ErtsMessageRef {
    /// `mp->m` of an internal message with initialized reference slots.
    // Port of erts/emulator/beam/erl_message.h (ERL_MESSAGE_REF_FIELDS__), OTP-29.1.1.
    pub(crate) fn gc_refs<'a>(node: NonNull<Self>) -> &'a mut [Term; 3] {
        // SAFETY: GC owns this private signal queue under MAIN and chooses initialized slots.
        unsafe { &mut (*node.as_ptr()).m }
    }

    /// `&sig->next`: `next` is the first word of every node.
    #[inline(always)]
    pub fn next_field(node: NonNull<Self>) -> InqField {
        InqField(node.as_ptr().cast())
    }

    /// The node a `next` field names (`*sig_qs.save` / `*last` / `*first`).
    #[inline(always)]
    pub fn load_next(field: InqField) -> Option<NonNull<Self>> {
        debug_assert!(!field.is_null());
        // SAFETY: an `InqField` is built only from a live node or a queue head (the contract
        // of every accessor here), and the queue owning it is still alive.
        unsafe { *field.0 }
    }

    /// Store `node` at the `next` field `field` names (`*last = node`).
    #[inline(always)]
    pub fn store_next(field: InqField, node: Option<NonNull<Self>>) {
        debug_assert!(!field.is_null());
        // SAFETY: as `load_next`; the writer has exclusive use of the queue owning the field.
        unsafe { *field.0 = node }
    }

    /// Unlink the successor of `node` (`node->next`, then clear it).
    #[inline(always)]
    pub fn take_next(node: NonNull<Self>) -> Option<NonNull<Self>> {
        let field = Self::next_field(node);
        let next = Self::load_next(field);
        Self::store_next(field, None);
        next
    }

    /// `ErtsSignalCommon.tag` (`ERL_MESSAGE_TERM` of a message).
    #[inline(always)]
    pub fn tag(node: NonNull<Self>) -> usize {
        crate::raw::node_tag(node.cast())
    }

    /// Replace the tag of a signal, keeping the inline-fragment bit of the node's allocation.
    #[inline(always)]
    pub fn set_tag(node: NonNull<Self>, tag: usize) {
        let previous = Self::tag(node);
        debug_assert!(
            !super::sigtag::is_host(previous),
            "a host node keeps its tag"
        );
        debug_assert!(super::sigtag::is_signal(previous) && super::sigtag::is_signal(tag));
        let tag = if super::sigtag::has_hfrag(previous) {
            super::sigtag::with_hfrag(tag)
        } else {
            tag
        };
        crate::raw::node_set_tag(node.cast(), tag);
    }

    /// Write the queue header of a signal that is the start of its host structure
    /// (`markp->sig.common.tag = ERTS_RECV_MARKER_TAG`), with the host bit set.
    ///
    /// Contract: `header` is word aligned and addresses [`super::NODE_HEADER_BYTES`] bytes
    /// that nothing else uses while the node is queued.
    #[inline(always)]
    pub fn write_host_header(header: NonNull<u8>, tag: usize) -> NonNull<Self> {
        debug_assert!(super::sigtag::is_signal(tag));
        crate::raw::node_header_write::<()>(header, super::sigtag::with_host(tag, true));
        header.cast()
    }

    /// `ErtsSignalCommon.specific.next`.
    #[inline(always)]
    pub fn specific(node: NonNull<Self>) -> InqField {
        InqField(crate::raw::node_specific(node.cast::<super::SignalNode<()>>()).cast())
    }

    /// Set `ErtsSignalCommon.specific.next`.
    #[inline(always)]
    pub fn set_specific(node: NonNull<Self>, specific: InqField) {
        crate::raw::node_set_specific(node.cast::<super::SignalNode<()>>(), specific.0.cast());
    }

    /// `ErtsNonMsgSignal.mlenoffs`.
    #[inline(always)]
    pub fn mlenoffs(node: NonNull<Self>) -> isize {
        crate::raw::node_mlenoffs(node.cast::<super::SignalNode<()>>())
    }

    /// Set `ErtsNonMsgSignal.mlenoffs`.
    #[inline(always)]
    pub fn set_mlenoffs(node: NonNull<Self>, mlenoffs: isize) {
        crate::raw::node_set_mlenoffs(node.cast::<super::SignalNode<()>>(), mlenoffs);
    }
}

const _: () = {
    use super::SignalNode;

    assert!(size_of::<ErtsMessageRef>() == 40);
    assert!(
        std::mem::offset_of!(ErtsMessageRef, next) == std::mem::offset_of!(SignalNode<()>, next)
    );
    assert!(ErtsMessageRef::DATA_OFFSET == std::mem::offset_of!(SignalNode<()>, specific));
    assert!(ErtsMessageRef::TERM_OFFSET == std::mem::offset_of!(SignalNode<()>, tag));
    assert!(ErtsMessageRef::TOKEN_OFFSET == 24);
    assert!(ErtsMessageRef::FROM_OFFSET == 32);
    assert!(ErtsMessageRef::HFRAG_OFFSET == 40);
};

/// `ErtsDistSpawnReplySigData` immediately after the used words of `ErtsMessage.hfrag`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsDistSpawnReplySigData), OTP-29.1.1.
#[repr(C)]
pub struct DistSpawnReplySigData {
    /// The prepared reply tuple.
    pub message: Term,
    /// The request reference copied into the fragment.
    pub reference: Term,
    /// The copied external child pid or the error atom.
    pub result: Term,
    link: Option<Link>,
    patch_point: *mut u64,
}

const _: () = assert!(size_of::<DistSpawnReplySigData>() == 5 * size_of::<u64>());

impl<T: SignalHost> OwnedSignal<T> {
    /// `erts_alloc_message(hsz, &hp)` with a prepared reply tuple and a spawn reply trailer.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply),
    // OTP-29.1.1.
    pub fn new_dist_spawn_reply(
        from: Term,
        reference: Term,
        result: Term,
        link: Option<Link>,
        token: Term,
    ) -> Self {
        use super::{SignalNode, message_node_layout, sigtag};

        let ref_sz = crate::size_object(reference);
        let (status, result_sz) = if result.as_atom().is_some() {
            (crate::atoms::ERROR, 0)
        } else {
            (crate::atoms::OK, crate::size_object(result))
        };
        let has_token = token != Term::NIL;
        let token_sz = if has_token && !token.is_immed() {
            crate::size_object(token)
        } else {
            0
        };
        let used = ref_sz + result_sz + 5 + token_sz;
        let words =
            used + size_of::<DistSpawnReplySigData>() / size_of::<u64>() + usize::from(has_token);
        let tag = sigtag::make_tag(
            sigtag::OP_DIST_SPAWN_REPLY,
            sigtag::TYPE_UNDEFINED,
            u32::from(has_token),
        );
        let node: NonNull<SignalNode<T>> = Self::alloc_node(message_node_layout(words), false);
        crate::raw::node_write_prefix(node, tag, words);
        let mut fragment = NodeFragment {
            memory: node.cast(),
            header: super::erts_msg_hfrag(node),
        };
        let mut heap = fragment.fragment_mut();
        let reference = crate::copy_struct(reference, &mut heap, ref_sz);
        let result = if result_sz == 0 {
            result
        } else {
            crate::copy_struct(result, &mut heap, result_sz)
        };
        let patch_point = heap.as_ptr().wrapping_add(ref_sz + result_sz + 1);
        let message = crate::TermBuilder::new(&mut heap).tuple4(
            Term::atom(crate::atoms::UNDEFINED),
            reference,
            Term::atom(status),
            result,
        );
        let token = if token_sz == 0 {
            token
        } else {
            crate::copy_struct(token, &mut heap, token_sz)
        };
        debug_assert_eq!(heap.used(), used);
        let trailer = heap
            .as_ptr()
            .wrapping_add(used)
            .cast::<DistSpawnReplySigData>();
        // SAFETY: the aligned trailer words were reserved after the copied terms and are
        // initialized here before the node is published.
        unsafe {
            trailer.write(DistSpawnReplySigData {
                message,
                reference,
                result,
                link,
                patch_point,
            });
        }
        if has_token {
            store(trailer.wrapping_add(1).addr(), token.word());
        }
        crate::raw::node_set_from(node, from);
        std::mem::forget(fragment);
        Self {
            node,
            _value: std::marker::PhantomData,
        }
    }

    fn dist_spawn_reply_trailer(
        node: NonNull<super::SignalNode<T>>,
    ) -> NonNull<DistSpawnReplySigData> {
        debug_assert!(super::sigtag::is_dist_spawn_reply(Self::tag_of(node)));
        let heap = super::erts_msg_hfrag(node).as_ptr();
        let tail = message_fragment_mem(heap).wrapping_add(message_fragment_used_size(heap));
        NonNull::new(tail.cast()).expect("spawn reply trailer")
    }

    /// Read the trailer of a live spawn reply signal.
    ///
    /// Contract: the queue or sender owns the node and does not change it during the borrow.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (get_dist_spawn_reply_data), OTP-29.1.1.
    pub fn dist_spawn_reply_data_of<'a>(
        node: NonNull<super::SignalNode<T>>,
    ) -> &'a DistSpawnReplySigData {
        // SAFETY: the caller holds an initialized spawn reply node for the borrow.
        unsafe { Self::dist_spawn_reply_trailer(node).as_ref() }
    }

    /// Take the proc half of the link before converting or destroying the signal.
    ///
    /// Contract: the caller owns the live spawn reply node exclusively.
    pub fn take_dist_spawn_reply_link_of(node: NonNull<super::SignalNode<T>>) -> Option<Link> {
        // SAFETY: the caller holds the spawn reply exclusively, so it can move this field.
        unsafe { Self::dist_spawn_reply_trailer(node).as_mut().link.take() }
    }

    /// Patch the first element of the prepared reply tuple.
    ///
    /// Contract: the caller owns the live spawn reply node exclusively.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_dist_spawn_reply), OTP-29.1.1.
    pub fn patch_dist_spawn_reply_tag_of(node: NonNull<super::SignalNode<T>>, tag: Term) {
        let data = Self::dist_spawn_reply_data_of(node);
        store(data.patch_point.addr(), tag.word());
    }

    /// The optional `ErtsDistSeqTokenSpawnReplySigData.token`.
    ///
    /// Contract: the caller owns the live spawn reply node.
    pub fn dist_spawn_reply_token_of(node: NonNull<super::SignalNode<T>>) -> Term {
        if super::sigtag::xtra(Self::tag_of(node)) == 0 {
            return Term::NIL;
        }
        let token = Self::dist_spawn_reply_trailer(node)
            .as_ptr()
            .wrapping_add(1);
        Term(load(token.addr()))
    }

    /// `clear_seq_token_spawn_reply` while the signal queue is locked.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (clear_seq_token_spawn_reply), OTP-29.1.1.
    pub fn clear_dist_spawn_reply_token_of(node: NonNull<super::SignalNode<T>>) {
        if super::sigtag::xtra(Self::tag_of(node)) != 0 {
            let token = Self::dist_spawn_reply_trailer(node)
                .as_ptr()
                .wrapping_add(1);
            store(token.addr(), Term::NIL.word());
        }
    }

    /// Chain a standalone tag buffer after the combined message fragment.
    ///
    /// Contract: MAIN owns the live combined message at `node`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_dist_spawn_reply), OTP-29.1.1.
    pub fn attach_dist_spawn_reply_tag_of(
        node: NonNull<super::SignalNode<T>>,
        fragment: NodeFragment,
    ) {
        debug_assert!(Self::message_words_of(node).combined());
        debug_assert!(fragment.is_message_buffer());
        let header = super::erts_msg_hfrag(node).as_ptr();
        crate::raw::message_fragment_set_next(
            fragment.header.as_ptr(),
            crate::raw::message_fragment_next(header),
        );
        crate::raw::message_fragment_set_next(header, fragment.header.as_ptr());
        std::mem::forget(fragment);
    }
}

/// `ErtsExitSignalData` after the used heap words of a prepared signal.
#[derive(Clone, Copy)]
pub struct ExitSignalData {
    /// Prepared EXIT or DOWN tuple.
    pub message: Term,
    /// Monitored object or exiting process or port.
    pub from: Term,
    /// Exit reason copied into this fragment.
    pub reason: Term,
    /// `u.ref` for DOWN. The link flag and connection ID share this word for EXIT.
    pub reference: Term,
}

impl ExitSignalData {
    /// Number of words following the heap terms (`sizeof(ErtsExitSignalData)`).
    pub const WORDS: usize = 4;

    /// Words of the signal data of a GEN_EXIT signal of `tag`: `ErtsSeqTokenExitSignalData`
    /// (the token after `ErtsExitSignalData`) with `ERTS_SIG_ALTACT_SIG_X_TOKEN`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal,
    // get_external_non_msg_signal), OTP-29.1.1.
    pub const fn words(tag: usize) -> usize {
        if super::sigtag::xtra(tag) & super::sigtag::ALTACT_TOKEN != 0 {
            Self::WORDS + 1
        } else {
            Self::WORDS
        }
    }
    /// `ERTS_SIG_LNK_X_FLAG_NORMAL_KILLS`.
    const NORMAL_KILLS: u64 = 1;
    /// `ERTS_SIG_LNK_X_FLAG_CONNECTION_LOST`.
    const CONNECTION_LOST: u64 = 2;

    /// The `u.link` member: `flags` in the low half, `connection_id` in the high half.
    pub fn link(normal_kills: bool, connection_id: Option<u32>) -> Term {
        let lost = connection_id.map_or(0, |id| u64::from(id) << 32 | Self::CONNECTION_LOST);
        Term(lost | if normal_kills { Self::NORMAL_KILLS } else { 0 })
    }

    /// Connection whose failure generated the exit, when the flag is set.
    pub fn connection_id(self) -> Option<u32> {
        let link = self.reference.word();
        (link & Self::CONNECTION_LOST != 0).then_some((link >> 32) as u32)
    }

    /// `xsigd->u.link.flags & ERTS_SIG_LNK_X_FLAG_NORMAL_KILLS`. erts reads the union as
    /// `u.link` also for a signal with `u.ref`: a boxed reference has tag `0b10`, so bit 0
    /// (the flag) is clear in that case.
    pub fn normal_kills(self) -> bool {
        self.reference.word() & Self::NORMAL_KILLS != 0
    }
}

impl FragmentMut<'_> {
    /// Write `ErtsExitSignalData` after the used words, outside the GC term area; with a
    /// `token` (`ERTS_SIG_ALTACT_SIG_X_TOKEN`), `ErtsSeqTokenExitSignalData`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    pub fn set_exit_signal_data(&mut self, data: ExitSignalData, token: Option<Term>) {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        let words = ExitSignalData::WORDS + usize::from(token.is_some());
        assert!(message_fragment_alloc_size(header) >= used + words);
        let tail = message_fragment_mem(header).wrapping_add(used);
        for (index, word) in [data.message, data.from, data.reason, data.reference]
            .into_iter()
            .chain(token)
            .enumerate()
        {
            store(tail.wrapping_add(index).addr(), word.word());
        }
    }

    /// `((ErtsSeqTokenExitSignalData *) xsigd)->token` of a GEN_EXIT signal of `tag`, `NIL`
    /// without `ERTS_SIG_ALTACT_SIG_X_TOKEN`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_exit_signal), OTP-29.1.1.
    pub fn exit_signal_token(&self, tag: usize) -> Term {
        if ExitSignalData::words(tag) == ExitSignalData::WORDS {
            return Term::NIL;
        }
        let header = self.header.as_ptr();
        let tail = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
        Term(load(tail.wrapping_add(ExitSignalData::WORDS).addr()))
    }

    /// `clear_seq_token_gen_exit`: `datap->token = NIL` of a GEN_EXIT signal of `tag` that
    /// carries a token.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (clear_seq_token_gen_exit), OTP-29.1.1.
    pub fn clear_exit_signal_token(&mut self, tag: usize) {
        if ExitSignalData::words(tag) == ExitSignalData::WORDS {
            return;
        }
        let header = self.header.as_ptr();
        let tail = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
        store(
            tail.wrapping_add(ExitSignalData::WORDS).addr(),
            Term::NIL.word(),
        );
    }

    /// Read the exit signal before converting or destroying its message node.
    ///
    /// # Safety
    ///
    /// The reserved tail is initialized as `ErtsExitSignalData`.
    pub unsafe fn exit_signal_data(&self) -> ExitSignalData {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        let tail = message_fragment_mem(header).wrapping_add(used);
        let field = |index| Term(load(tail.wrapping_add(index).addr()));
        ExitSignalData {
            message: field(0),
            from: field(1),
            reason: field(2),
            reference: field(3),
        }
    }

    /// `tpl[1] = tag` of the DOWN tuple `xsigd->message`, which lives in this signal's
    /// fragment chain (the inline fragment, or the decode buffer of a reason from another node).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming,
    // ERTS_SIG_Q_OP_MONITOR_DOWN, ERTS_ML_FLG_TAG), OTP-29.1.1.
    pub fn set_down_tag(&mut self, message: Term, tag: Term) {
        assert_eq!(message.word() & 3, 2, "a boxed DOWN tuple");
        let tuple = usize::from_ne_bytes((message.word() - 2).to_ne_bytes());
        assert_eq!(
            load(tuple),
            5 << 6 | crate::ARITY,
            "a prepared DOWN 5-tuple"
        );
        store(tuple + size_of::<u64>(), tag.word());
    }

    /// `erts_make_dist_ext_copy(dist_ext, hp)` after `ErtsExitSignalData` of a combined exit
    /// signal from another node whose message was not fragmented.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    pub fn place_exit_dist_ext(&mut self, tag: usize, edep: crate::dist_ext::DistExtCopy<'_>) {
        crate::raw::dist_ext::place_dist_ext_at(self.header, ExitSignalData::words(tag), edep);
    }

    /// `hfrag->next = dist_ext_hfrag` of a combined exit signal from another node whose message
    /// was fragmented: the buffer holds the `ErtsDistExternal` at its used size.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (send_gen_exit_signal), OTP-29.1.1.
    pub fn set_exit_dist_ext_hfrag(&mut self, hfrag: crate::dist_ext::DistExtFragment) {
        let header = self.header.as_ptr();
        assert!(crate::raw::message_fragment_next(header).is_null());
        let next = hfrag
            .into_message_data()
            .header()
            .expect("the dist ext buffer");
        crate::raw::message_fragment_set_next(header, next.as_ptr());
    }

    /// `get_external_non_msg_signal` of an exit signal whose reason is not yet decoded.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (get_external_non_msg_signal),
    // OTP-29.1.1.
    pub fn exit_dist_ext(&mut self, tag: usize) -> &mut crate::dist_ext::ExternalHeader {
        // The contract of get_dist_ext_at: send_gen_exit_signal placed the descriptor and only
        // the decode or the cleanup frees it; this handle borrows the node exclusively.
        let next = crate::raw::message_fragment_next(self.header.as_ptr());
        match NonNull::new(next) {
            None => crate::raw::dist_ext::get_dist_ext_at(self.header, ExitSignalData::words(tag)),
            Some(next) => crate::raw::dist_ext::get_dist_ext(next),
        }
    }

    /// The decoded reason of an exit signal from another node, built with its `message`
    /// tuple in `hfrag`: `xsigd->message`, `xsigd->reason`, `erts_free_dist_ext_copy(edep)`, and
    /// `hfrag` chained after the inline fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist, non-message
    // signal), OTP-29.1.1.
    pub fn set_decoded_exit(
        &mut self,
        tag: usize,
        message: Term,
        reason: Term,
        hfrag: NodeFragment,
    ) {
        free_exit_dist_ext(self.header, tag);
        let header = self.header.as_ptr();
        let tail = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
        store(tail.addr(), message.word());
        store(tail.wrapping_add(2).addr(), reason.word());
        self.attach_message_buffer(hfrag);
    }

    /// Put a standalone fragment chain after this combined message's inline fragment:
    /// `last->next = msgp->hfrag.next; msgp->hfrag.next = factory.heap_frags`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_decode_dist), OTP-29.1.1.
    pub fn attach_message_buffer(&mut self, buffer: NodeFragment) {
        debug_assert!(buffer.is_message_buffer());
        let header = self.header.as_ptr();
        crate::raw::message_fragment_set_next(
            last_fragment(buffer.header.as_ptr()),
            crate::raw::message_fragment_next(header),
        );
        crate::raw::message_fragment_set_next(header, into_message_buffer(buffer).as_ptr());
    }
}

/// A monitor tag stored as an immediate term or a continuation pointer to its owned buffer.
/// Only the origin process under MAIN takes the word. Final monitor release drops any buffer
/// that was never transferred to a message.
// Port of erts/emulator/beam/erl_monitor_link.c (mk_heap_fragment_eterm) and
// erts/emulator/beam/erl_proc_sig_queue.c (save_heap_frag_eterm), OTP-29.1.1.
#[derive(Debug)]
#[repr(transparent)]
pub struct HeapFragmentTerm(AtomicU64);

impl HeapFragmentTerm {
    /// Nothing saved (`NIL`, no buffer), as `nodedown = {NIL, NULL}` in dist.c.
    pub const fn nil() -> Self {
        Self(AtomicU64::new(Term::NIL.0))
    }

    /// Save `term` in an empty holder (`nodedown.reason` / `nodedown.bp` of dist.c
    /// erts_do_net_exits).
    pub fn set(&self, term: Term) {
        let saved = std::mem::ManuallyDrop::new(Self::new(term));
        let old = self
            .0
            .swap(saved.0.load(Ordering::Relaxed), Ordering::Relaxed);
        debug_assert!(!crate::is_cp(old), "the holder was empty");
    }

    /// Save a tag in the monitor, with the boxed term's root in the buffer's final word.
    pub fn new(term: Term) -> Self {
        let word = if term.is_pointer() {
            let words = crate::size_object(term);
            let mut buffer = NodeFragment::new_message_buffer(words + 1);
            let term = crate::copy_struct(term, &mut buffer.fragment_mut(), words);
            let tail = buffer.as_ptr().wrapping_add(words);
            store(tail.addr(), term.word());
            let header = buffer.header.as_ptr().expose_provenance();
            std::mem::forget(buffer);
            header as u64
        } else {
            term.word()
        };
        Self(AtomicU64::new(word))
    }

    /// `bp->off_heap.first` of the buffer holding the term, `None` for an immediate term
    /// (`get_hidden_heap_frag(val)` is `NULL`).
    // Port of erts/emulator/beam/erl_node_tables.c (get_hidden_heap_frag), OTP-29.1.1.
    pub fn off_heap_first(&self) -> Option<usize> {
        let word = self.0.load(Ordering::Relaxed);
        crate::is_cp(word)
            .then(|| crate::raw::message_fragment_off_heap_first(word as *mut HeapFragment))
    }

    /// Read the stored term while the monitor owns it.
    pub fn term(&self) -> Term {
        let word = self.0.load(Ordering::Relaxed);
        if crate::is_cp(word) {
            heap_fragment_term(word as *mut HeapFragment)
        } else {
            Term(word)
        }
    }

    /// Copy the stored term into a fresh message buffer if non-immediate, leaving the
    /// monitor's saved copy intact for persistent monitors (`ERTS_MON_TYPE_TIME_OFFSET`).
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (copy_heap_frag_eterm), OTP-29.1.1.
    pub fn copy(&self) -> (Term, Option<NodeFragment>) {
        let word = self.0.load(Ordering::Relaxed);
        if !crate::is_cp(word) {
            return (Term(word), None);
        }
        let src = heap_fragment_term(word as *mut HeapFragment);
        let words = crate::size_object(src);
        let mut buffer = NodeFragment::new_message_buffer(words);
        let term = crate::copy_struct(src, &mut buffer.fragment_mut(), words);
        (term, Some(buffer))
    }

    /// Transfer the tag and any fragment to the receiver.
    pub fn take(&self) -> (Term, Option<NodeFragment>) {
        let word = self.0.swap(Term::NIL.word(), Ordering::Relaxed);
        if !crate::is_cp(word) {
            return (Term(word), None);
        }
        let header =
            NonNull::new(word as *mut HeapFragment).expect("a saved tag buffer has an address");
        let buffer = NodeFragment {
            memory: header.cast(),
            header,
        };
        let term = heap_fragment_term(header.as_ptr());
        (term, Some(buffer))
    }
}

impl Drop for HeapFragmentTerm {
    fn drop(&mut self) {
        drop(self.take().1);
    }
}

fn heap_fragment_term(fragment: *mut super::HeapFragment) -> Term {
    let words = message_fragment_mem(fragment);
    let used = message_fragment_used_size(fragment);
    Term(load(words.wrapping_add(used) as usize))
}

impl super::InlineHeapOwners {
    /// Reclaim an owning monitor off-heap chain.
    ///
    /// # Safety
    /// The caller transfers the live chain of copied identity terms exactly once.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_destroy__), OTP-29.1.1.
    pub unsafe fn from_monitor_off_heap_head(head: usize) -> Self {
        let mut owners = Self::new();
        owners.0.0.first = head;
        owners
    }
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Push a detached signal onto the pending sync-suspend list.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_sync_suspend), OTP-29.1.1.
    pub fn push_pending(self, head: &mut Option<Self>) {
        let next = head
            .take()
            .map_or(0, |node| node.into_raw().as_ptr() as u64);
        store(self.raw_header().as_ptr() as usize, next);
        *head = Some(self);
    }

    /// Unlink the first pending sync-suspend signal.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_pending_suspend), OTP-29.1.1.
    pub fn pop_pending(head: &mut Option<Self>) -> Option<Self> {
        let mut node = head.take()?;
        let next = std::ptr::NonNull::new(
            load(node.raw_header().as_ptr() as usize) as *mut super::SignalNode<T>
        );
        // SAFETY: the pending list owns the next signal, transferred above by into_raw.
        *head = next.map(|next| unsafe { Self::from_raw(next) });
        node.clear_next();
        Some(node)
    }

    /// Borrow the value and its inline fragment from the same message node.
    ///
    /// # Safety
    ///
    /// The caller exclusively owns the live, non-host node for the duration of `f`.
    pub unsafe fn with_parts_mut<R>(
        node: std::ptr::NonNull<super::SignalNode<T>>,
        f: impl FnOnce(&mut T, Option<FragmentMut<'_>>) -> R,
    ) -> R {
        assert!(super::sigtag::has_value(OwnedSignal::tag_of(node)));
        let header = OwnedSignal::has_hfrag_of(node).then(|| FragmentMut {
            header: std::ptr::NonNull::new(
                node.as_ptr()
                    .cast::<u8>()
                    .wrapping_add(ErtsMessageRef::HFRAG_OFFSET)
                    .cast(),
            )
            .expect("inline fragment address"),
            _node: std::marker::PhantomData,
        });
        f(crate::raw::node_value_mut(node), header)
    }

    /// [`OwnedSignal::with_parts_mut`] of a message node: its `data`, `m[0]` and `m[1]` and
    /// its inline fragment (`ERTS_MSG_COMBINED_HFRAG`).
    ///
    /// Contract: the caller exclusively owns the live message node for the duration of `f`.
    pub fn with_message_parts_mut<R>(
        node: std::ptr::NonNull<super::SignalNode<T>>,
        f: impl FnOnce(&mut super::MessageWords, Option<FragmentMut<'_>>) -> R,
    ) -> R {
        assert!(OwnedSignal::is_message_of(node));
        let header = OwnedSignal::has_hfrag_of(node).then(|| FragmentMut {
            header: std::ptr::NonNull::new(
                node.as_ptr()
                    .cast::<u8>()
                    .wrapping_add(ErtsMessageRef::HFRAG_OFFSET)
                    .cast(),
            )
            .expect("inline fragment address"),
            _node: std::marker::PhantomData,
        });
        f(crate::raw::node_message_words_mut(node), header)
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (area_literal_size, area_literal_copy),
// OTP-29.1.1.
fn area_literal_words(fragment: *mut super::HeapFragment, mut visit: impl FnMut(*mut u64, Term)) {
    let mem = message_fragment_mem(fragment);
    let used = message_fragment_used_size(fragment);
    let mut at = 0;
    while at < used {
        let address = mem.wrapping_add(at);
        let word = load(address as usize);
        match word & 3 {
            1 | 2 => {
                visit(address, Term(word));
                at += 1;
            }
            0 => {
                at += match word & 63 {
                    crate::ARITY | crate::RECORD => 1,
                    crate::FUN => 2,
                    crate::MAP => 1 + ((word >> 8) & 255) as usize,
                    crate::SUB_BITS => {
                        let orig = address.wrapping_add(4);
                        visit(orig, Term(load(orig as usize)));
                        1 + (word >> 6) as usize
                    }
                    _ => 1 + (word >> 6) as usize,
                };
            }
            _ => at += 1,
        }
    }
}

pub(super) fn area_literal_size(
    fragment: *mut super::HeapFragment,
    in_area: &impl Fn(Term) -> bool,
) -> usize {
    let mut size = 0;
    area_literal_words(fragment, |_, term| {
        if in_area(term) {
            size += crate::size_object(term);
        }
    });
    size
}

pub(super) fn area_literal_copy(
    fragment: *mut super::HeapFragment,
    in_area: &impl Fn(Term) -> bool,
    dest: &mut FragmentMut<'_>,
) {
    area_literal_words(fragment, |address, term| {
        if in_area(term) {
            store(address as usize, crate::copy_term(term, dest).word());
        }
    });
}

// Port of erts/emulator/beam/erl_message.c (erts_resize_message_buffer), OTP-29.1.1.
pub(super) fn resize_message_buffer(fragment: &mut super::NodeFragment, root: &mut Term) {
    let (mem, allocated) = fragment.head_bounds();
    let used = message_fragment_used_size(fragment.header.as_ptr());
    if used >= allocated - allocated / 16 {
        return;
    }
    assert!(!fragment.has_next());
    let header_bytes = std::mem::size_of::<super::HeapFragment>();
    let word_bytes = std::mem::size_of::<u64>();
    let block = arinsal_alloc::typed::erts_realloc(
        super::ErtsAlcType::HEAP_FRAG,
        fragment.memory,
        header_bytes + used * word_bytes,
    );
    fragment.memory = block;
    fragment.header = block.cast();
    // SAFETY: realloc preserved the initialized header and used words, with unique ownership.
    let header = unsafe { fragment.header.as_mut() };
    header.alloc_size = used;
    crate::gc::offset_message_fragment(
        message_fragment_mem(fragment.header.as_ptr()),
        used,
        mem as usize,
        &mut header.off_heap,
        root,
    );
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Trim a built message's inline fragment and adjust the root if its node moves.
    // Port of erts/emulator/beam/erl_message.h (erts_shrink_message) and erl_message.c
    // (erts_realloc_shrink_message), OTP-29.1.1.
    pub fn shrink_message(&mut self, root: &mut Term) {
        let header = self.header().expect("message has an inline fragment");
        if !crate::raw::message_fragment_next(header.as_ptr()).is_null() {
            return;
        }
        let used = message_fragment_used_size(header.as_ptr());
        if used == 0 {
            // `nmp = erts_alloc_message(0, NULL)` takes TERM, FROM and TOKEN of `mp`.
            let from = self.from();
            let old = self.message_words();
            let words = super::MessageWords {
                data: None,
                term: old.term,
                token: old.token(),
            };
            *self = Self::new_message(words, 0);
            self.set_from(from);
            return;
        }
        let allocated = message_fragment_alloc_size(header.as_ptr());
        if used >= allocated - allocated / 16 {
            return;
        }
        let old_start = message_fragment_mem(header.as_ptr()).addr();
        let layout = super::message_node_layout(used);
        let header_offset = super::ErtsMessageRef::HFRAG_OFFSET;
        let memory = arinsal_alloc::typed::erts_realloc(
            super::ErtsAlcType::MSG,
            self.node.cast(),
            layout.size(),
        );
        self.node = memory.cast();
        let new_header = memory
            .as_ptr()
            .wrapping_add(header_offset)
            .cast::<HeapFragment>();
        // SAFETY: this unqueued node owns the initialized header preserved by realloc.
        let header = unsafe { &mut *new_header };
        header.alloc_size = used;
        crate::gc::offset_message_fragment(
            message_fragment_mem(new_header),
            used,
            old_start,
            &mut header.off_heap,
            root,
        );
    }
}

impl FragmentMut<'_> {
    /// Store `ErtsSyncSuspendRequest` beyond the fragment's used heap words.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_sync_suspend), OTP-29.1.1.
    pub fn set_sync_suspend_data(&mut self, message: Term, requester: Term, asynchronous: bool) {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        assert!(message_fragment_alloc_size(header) >= used + 3);
        let data = message_fragment_mem(header).wrapping_add(used);
        store(data.addr(), message.word());
        store(data.wrapping_add(1).addr(), requester.word());
        store(data.wrapping_add(2).addr(), u64::from(asynchronous));
    }

    /// Store `ErtsNifSelectSignalData` in the two reserved words after the message data.
    pub fn set_nif_select_data(&mut self, message: Term, fd: RawFd) {
        let header = self.header.as_ptr();
        let used = message_fragment_used_size(header);
        assert!(message_fragment_alloc_size(header) >= used + 2);
        let data = message_fragment_mem(header).wrapping_add(used);
        store(data.addr(), message.word());
        store(data.wrapping_add(1).addr(), fd as u32 as u64);
    }

    /// Link a standalone heap-fragment chain onto this inline fragment (`mp->hfrag.next = next`).
    // Port of erts/emulator/beam/erl_nif.c:824 (erts_create_message_from_nif_env), OTP-29.1.1.
    pub fn set_next(&mut self, next: NodeFragment) {
        debug_assert!(next.is_message_buffer());
        debug_assert!(crate::raw::message_fragment_next(self.header.as_ptr()).is_null());
        crate::raw::message_fragment_set_next(self.header.as_ptr(), next.header.as_ptr());
        std::mem::forget(next);
    }

    /// Read the NIF select data while its message is still linked in the queue.
    ///
    /// # Safety
    ///
    /// This fragment's tail was initialized with `set_nif_select_data`.
    // Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.
    pub unsafe fn nif_select_data(&self) -> (Term, RawFd) {
        // SAFETY: the caller identified this fragment as a prepared select.
        unsafe { nif_select_data(self.header) }
    }
}

// Port of erts/emulator/sys/common/erl_check_io.c (erts_io_handle_nif_select), OTP-29.1.1.
unsafe fn nif_select_data(header: NonNull<HeapFragment>) -> (Term, RawFd) {
    let used = message_fragment_used_size(header.as_ptr());
    let data = message_fragment_mem(header.as_ptr()).wrapping_add(used);
    // SAFETY: the prepared select's tail has both initialized words.
    let message = Term(load(data.addr()));
    let fd = load(data.wrapping_add(1).addr()) as RawFd;
    (message, fd)
}

impl<T: SignalHost> OwnedSignal<T> {
    /// Allocate the ping signal and its `{Ref, false}` response in one message block.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3027 (erts_proc_sig_send_is_alive_request),
    // OTP-29.1.1.
    pub fn new_is_alive_request(reference: Term, requester: Term) -> Self {
        use super::{message_node_layout, sigtag};
        let ref_size = crate::size_object(reference);
        let words = ref_size + 3 + 2;
        let tag = sigtag::make_tag(sigtag::OP_IS_ALIVE, sigtag::TYPE_UNDEFINED, 0);
        let node = Self::alloc_node(message_node_layout(words), false);
        crate::raw::node_write_prefix(node, tag, words);
        let mut node = Self {
            node,
            _value: std::marker::PhantomData,
        };
        let mut fragment = node
            .heap_fragment()
            .expect("an is-alive request has a fragment");
        let reference = crate::copy_struct(reference, &mut fragment, ref_size);
        let message = crate::TermBuilder::new(&mut fragment)
            .tuple2(reference, Term::atom(crate::atoms::FALSE));
        let header = fragment.header.as_ptr();
        let data = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
        store(data.addr(), message.word());
        store(data.wrapping_add(1).addr(), requester.word());
        node
    }

    /// Convert the request into its prepared response, retaining its fragment.
    ///
    /// # Safety
    /// The node must have been initialized by `new_is_alive_request`.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c:3625 (is_alive_response), OTP-29.1.1.
    pub unsafe fn is_alive_response(&mut self, alive: bool) -> Term {
        assert_eq!(super::sigtag::op(self.tag()), super::sigtag::OP_IS_ALIVE);
        let header = self.header().expect("is-alive request fragment").as_ptr();
        let data = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
        let message = Term(load(data.addr()));
        let requester = Term(load(data.wrapping_add(1).addr()));
        if alive {
            // SAFETY: this is the tuple reserved in and exclusively owned by this request.
            store(
                unsafe { message.raw_ptr() }.wrapping_add(2).addr(),
                Term::atom(crate::atoms::TRUE).word(),
            );
        }
        self.convert_to_message(super::MessageWords {
            data: Some(super::MessageData::combined()),
            term: message,
            token: Term::atom(crate::atoms::UNDEFINED),
        });
        self.clear_next();
        self.set_from(Term::atom(crate::atoms::SYSTEM));
        requester
    }

    /// Read the inline `ErtsSyncSuspendRequest`.
    ///
    /// # Safety
    ///
    /// The caller owns a node initialized by `FragmentMut::set_sync_suspend_data`, with its
    /// message containing a two-tuple in the fragment.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sync_suspend_reply), OTP-29.1.1.
    pub unsafe fn sync_suspend_request(&self) -> (Term, Term, bool) {
        let header = self.header().expect("sync suspend fragment").as_ptr();
        let data = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
        let message = Term(load(data.addr()));
        let requester = Term(load(data.wrapping_add(1).addr()));
        let asynchronous = load(data.wrapping_add(2).addr()) != 0;
        (message, requester, asynchronous)
    }

    /// Patch the result in the prepared sync suspend reply.
    ///
    /// # Safety
    /// The node is the converted sync suspend signal and owns the reply tuple.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (sync_suspend_reply), OTP-29.1.1.
    pub unsafe fn patch_sync_suspend_reply(&mut self, result: Term) {
        let message = self.message_words().term;
        // SAFETY: the exclusively owned fragment contains the prepared two-tuple.
        store(
            unsafe { message.raw_ptr() }.wrapping_add(2).addr(),
            result.word(),
        );
    }

    /// Read `ErtsNifSelectSignalData` from the prepared message's fragment.
    ///
    /// # Safety
    ///
    /// The node must have been prepared with `FragmentMut::set_nif_select_data` after
    /// allocating the message term. Its used size must still name the same tail.
    pub unsafe fn nif_select_data(&self) -> (Term, RawFd) {
        let header = self.header().expect("a prepared select has a fragment");
        // SAFETY: the caller identified this node as a prepared select.
        unsafe { nif_select_data(header) }
    }
}

/// `clear_seq_token_altact_msg` of a local alternative-action signal of `tag`: the token
/// element of its info tuple `info` becomes `NIL`, so the message the signal turns into carries
/// no token. A signal without a token element is left alone.
///
/// Contract: `info` is the live info tuple of the signal, writable by the caller (the signal's
/// queue is locked or owned).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (clear_seq_token_altact_msg), OTP-29.1.1.
pub fn clear_altact_seq_token(tag: usize, info: Term) {
    if !super::sigtag::is_local_altact(tag)
        || super::sigtag::xtra(tag) & super::sigtag::ALTACT_TOKEN == 0
    {
        return;
    }
    let ix = if super::sigtag::xtra(tag) & super::sigtag::ALTACT_ALIAS != 0 {
        4
    } else {
        3
    };
    debug_assert!(crate::raw::Tuple::try_from(info).is_ok_and(|tuple| tuple.arity() >= ix));
    let tuple = usize::from_ne_bytes((info.word() & !7).to_ne_bytes());
    store(tuple + ix * std::mem::size_of::<u64>(), Term::NIL.word());
}

/// The heap fragment of a local `ERTS_SIG_Q_TYPE_HEAP_FRAG` alternative-action signal: its
/// address is split into the low and high halves at the end of the signal's info tuple
/// (`ERL_MESSAGE_FROM`), which lives in that fragment.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (get_altact_msg_data,
// erts_proc_sig_cleanup_non_msg_signal), OTP-29.1.1.
pub(crate) fn altact_heap_frag(info: Term) -> NodeFragment {
    let tuple = crate::raw::Tuple::try_from(info).expect("alternative-action info tuple");
    let (mut low, mut high) = (Term::NIL, Term::NIL);
    for element in tuple.elements() {
        (low, high) = (high, element);
    }
    // unsigned_val and the two 32-bit invariants of get_altact_msg_data on ARCH_64.
    debug_assert!(low.as_small().is_some() && high.as_small().is_some());
    let low = low.word() >> 4;
    let high = high.word() >> 4;
    debug_assert!(low <= u64::from(u32::MAX) && high <= u64::from(u32::MAX));
    let address = (high << 32) | low;
    let header = NonNull::new(address as *mut HeapFragment).expect("heap fragment address");
    // SAFETY: the info tuple names the message buffer the sender handed over with the signal
    // (`into_message_buffer`), owned by the signal until it is converted or cleaned up.
    unsafe { from_message_buffer(header) }
}

/// `erts_free_dist_ext_copy(get_external_non_msg_signal(sig))` of an undecoded exit signal
/// whose inline fragment is at `header`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_cleanup_non_msg_signal,
// get_external_non_msg_signal), OTP-29.1.1.
pub(super) fn free_exit_dist_ext(header: NonNull<HeapFragment>, tag: usize) {
    match NonNull::new(crate::raw::message_fragment_next(header.as_ptr())) {
        None => crate::raw::dist_ext::free_dist_ext_copy_at(header, ExitSignalData::words(tag)),
        Some(next) => crate::raw::dist_ext::free_dist_ext_copy(next),
    }
}

/// `ERTS_SIG_IS_GEN_EXIT_EXTERNAL`: `is_non_value(xsigd->reason)` of the exit signal whose
/// inline fragment is at `header`.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_IS_GEN_EXIT_EXTERNAL), OTP-29.1.1.
pub(super) fn gen_exit_is_external(header: NonNull<HeapFragment>) -> bool {
    let header = header.as_ptr();
    let tail = message_fragment_mem(header).wrapping_add(message_fragment_used_size(header));
    Term(load(tail.wrapping_add(2).addr())).is_non_value()
}

/// One-word owning slot for `esdp->pending_signal.sig` (`ErtsSignal *`), keeping the nullable
/// pointer niche that `Option<OwnedSignal<T>>` loses through `Cell`.
// Port of erts/emulator/beam/erl_process.h:729-735 (`ErtsSchedulerData_.pending_signal.sig`),
// OTP-29.1.1.
#[repr(transparent)]
pub struct PendingSignal<T: SignalHost>(Cell<Option<NonNull<SignalNode<T>>>>);

const _: () =
    assert!(std::mem::size_of::<Cell<Option<NonNull<u8>>>>() == std::mem::size_of::<usize>());

impl<T: SignalHost> Default for PendingSignal<T> {
    fn default() -> Self {
        Self(Cell::new(None))
    }
}

impl<T: SignalHost> PendingSignal<T> {
    #[inline(always)]
    fn take_raw(node: Option<NonNull<SignalNode<T>>>) -> Option<OwnedSignal<T>> {
        // SAFETY: every pointer stored in `PendingSignal` came from `OwnedSignal::into_raw`
        // and this slot was its sole owner until moved out once here.
        node.map(|node| unsafe { OwnedSignal::from_raw(node) })
    }

    /// Take the held signal, leaving the slot empty (`NULL`).
    #[inline(always)]
    pub fn take(&self) -> Option<OwnedSignal<T>> {
        Self::take_raw(self.0.take())
    }

    /// Store `signal` and return any previously held signal.
    #[inline(always)]
    pub fn replace(&self, signal: OwnedSignal<T>) -> Option<OwnedSignal<T>> {
        Self::take_raw(self.0.replace(Some(signal.into_raw())))
    }
}

impl<T: SignalHost> Drop for PendingSignal<T> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

/// A reference a queued message or signal holds, as `erts_proc_sig_debug_foreach_sig` hands
/// them to its callbacks.
pub enum DebugSigRef<'a> {
    /// `oh_func(&hfrag->off_heap)`: the `off_heap.first` of one heap fragment.
    OffHeap(usize),
    /// `ext_func(edep)`: the `DistEntry *` of `edep->dep`.
    DistEntry(&'a crate::DistEntryHead),
}

/// `oh_func` of each fragment of the chain from `header` (`debug_foreach_sig_heap_frags`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c (debug_foreach_sig_heap_frags), OTP-29.1.1.
fn debug_foreach_heap_frags(mut header: *mut HeapFragment, f: &mut impl FnMut(DebugSigRef<'_>)) {
    while !header.is_null() {
        f(DebugSigRef::OffHeap(
            crate::raw::message_fragment_off_heap_first(header),
        ));
        header = crate::raw::message_fragment_next(header);
    }
}

/// `ext_func(edep)` of the descriptor in the fragment at `header` (`erts_get_dist_ext`).
fn debug_dist_entry_of(header: NonNull<HeapFragment>, f: &mut impl FnMut(DebugSigRef<'_>)) {
    if let Some(dep) = crate::raw::dist_ext::get_dist_ext(header).dep() {
        f(DebugSigRef::DistEntry(dep));
    }
}

impl<T: SignalHost> OwnedSignal<T> {
    /// The references of a queued message: its attached fragments, and the dist entry of an
    /// undecoded distribution message. The caller blocks thread progress.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_message), OTP-29.1.1.
    pub fn debug_foreach_message_ref(
        node: NonNull<SignalNode<T>>,
        mut f: impl FnMut(DebugSigRef<'_>),
    ) {
        let words = Self::message_words_of(node);
        let Some(data) = &words.data else { return };
        let header = if data.is_combined() {
            Some(super::erts_msg_hfrag(node))
        } else {
            data.header()
        };
        if !data.is_combined()
            && words.is_external()
            && let Some(header) = header
        {
            debug_dist_entry_of(header, &mut f);
        }
        debug_foreach_heap_frags(header.map_or(std::ptr::null_mut(), NonNull::as_ptr), &mut f);
    }

    /// The `ERTS_SIG_Q_TYPE_GEN_EXIT` case of `erts_proc_sig_debug_foreach_sig`: the fragments
    /// of an internal exit signal, the first fragment and the dist entry of an undecoded one.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig,
    // get_external_non_msg_signal), OTP-29.1.1.
    pub fn debug_foreach_gen_exit_ref(
        node: NonNull<SignalNode<T>>,
        mut f: impl FnMut(DebugSigRef<'_>),
    ) {
        let tag = Self::tag_of(node);
        let header = super::erts_msg_hfrag(node);
        if !gen_exit_is_external(header) {
            debug_foreach_heap_frags(header.as_ptr(), &mut f);
            return;
        }
        f(DebugSigRef::OffHeap(
            crate::raw::message_fragment_off_heap_first(header.as_ptr()),
        ));
        let ext = match NonNull::new(crate::raw::message_fragment_next(header.as_ptr())) {
            None => crate::raw::dist_ext::get_dist_ext_at(header, ExitSignalData::words(tag)),
            Some(next) => crate::raw::dist_ext::get_dist_ext(next),
        };
        if let Some(dep) = ext.dep() {
            f(DebugSigRef::DistEntry(dep));
        }
    }

    /// `debug_foreach_sig_heap_frags(&sig->hfrag)`: the inline fragment of a signal and its
    /// chain.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig,
    // ERTS_SIG_Q_OP_ADJ_MSGQ and ERTS_SIG_Q_OP_PERSISTENT_MON_MSG), OTP-29.1.1.
    pub fn debug_foreach_inline_hfrag_ref(
        node: NonNull<SignalNode<T>>,
        mut f: impl FnMut(DebugSigRef<'_>),
    ) {
        if Self::has_hfrag_of(node) {
            debug_foreach_heap_frags(super::erts_msg_hfrag(node).as_ptr(), &mut f);
        }
    }

    /// The fragments an alternative-action signal attaches: none on the heap, its inline
    /// fragment chain for off-heap and distributed ones, the buffer its info tuple names for a
    /// heap-fragment one.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_debug_foreach_sig,
    // get_altact_msg_data), OTP-29.1.1.
    pub fn debug_foreach_altact_ref(
        node: NonNull<SignalNode<T>>,
        mut f: impl FnMut(DebugSigRef<'_>),
    ) {
        let tag = Self::tag_of(node);
        match super::sigtag::ty(tag) {
            super::sigtag::TYPE_HEAP => {}
            super::sigtag::TYPE_HEAP_FRAG => {
                // The fragment stays owned by the signal; only its address is read.
                let fragment =
                    std::mem::ManuallyDrop::new(altact_heap_frag(crate::raw::node_from(node)));
                debug_foreach_heap_frags(fragment.header.as_ptr(), &mut f);
            }
            _ => debug_foreach_heap_frags(super::erts_msg_hfrag(node).as_ptr(), &mut f),
        }
    }
}
