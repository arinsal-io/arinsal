// Port of erts/emulator/beam/erl_message.h:72-78 (ErlHeapFragment, ERTS_HEAP_FRAG_SIZE,
// ERTS_INIT_HEAP_FRAG) and erl_message.c (new_message_buffer, free_message_buffer), OTP-29.1.1.
//
//! The process heap fragment (`ErlHeapFragment`): one `ERTS_ALC_T_HEAP_FRAG` block holding the
//! `next` link of the `c_p->mbuf` list, the fragment's off-heap list, `alloc_size`,
//! `used_size` and then the words (`mem`). All `unsafe` for heap fragment headers lives here;
//! the rest of the crate holds a [`HeapFrag`] and calls its safe accessors.

use std::alloc::{Layout, handle_alloc_error};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::bits::{RefcBinary, WritableBinary};
use crate::heap::ErlOffHeap;
use crate::{HeapAlloc, MagicBin, Node};
use arinsal_alloc::raw::OwnedBinaryRef;
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};

/// erts `ErlHeapFragment`. The words follow the header in the same block.
#[repr(C)]
pub struct ErlHeapFragment {
    /// Next fragment of the list (`next`), null at its end.
    pub(crate) next: *mut ErlHeapFragment,
    /// Off-heap objects of the words (`off_heap`).
    pub(crate) off_heap: ErlOffHeap,
    /// Words allocated after the header (`alloc_size`).
    pub(crate) alloc_size: usize,
    /// Words in use (`used_size`).
    pub(crate) used_size: usize,
    pub(crate) mem: [u64; 0],
}

/// `offsetof(ErlHeapFragment, mem)`.
pub(crate) const HEAP_FRAG_MEM_OFFSET: usize = std::mem::offset_of!(ErlHeapFragment, mem);
const _: () = assert!(HEAP_FRAG_MEM_OFFSET == std::mem::size_of::<ErlHeapFragment>());

const NEXT: usize = std::mem::offset_of!(ErlHeapFragment, next);
const OFF_HEAP_FIRST: usize =
    std::mem::offset_of!(ErlHeapFragment, off_heap) + std::mem::offset_of!(ErlOffHeap, first);
const OFF_HEAP_OVERHEAD: usize =
    std::mem::offset_of!(ErlHeapFragment, off_heap) + std::mem::offset_of!(ErlOffHeap, overhead);
const ALLOC_SIZE: usize = std::mem::offset_of!(ErlHeapFragment, alloc_size);
const USED_SIZE: usize = std::mem::offset_of!(ErlHeapFragment, used_size);

/// `ERTS_INVALID_HFRAG_PTR` (erl_gc.h): `((ErlHeapFragment *) ~((UWord) 7))`, the value of
/// `live_hf_end` that names no fragment, as an address.
pub const INVALID_HFRAG_PTR: usize = !7;

/// One live heap fragment. The handle does not own the block: the list it is on does, and
/// [`free_message_buffer`] frees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(transparent)]
pub(crate) struct HeapFrag(NonNull<ErlHeapFragment>);

impl HeapFrag {
    /// The fragment at `ptr`, `None` for null.
    ///
    /// Contract: a non-null `ptr` is a live fragment of [`HeapFrag::new_message_buffer`].
    #[inline(always)]
    pub(crate) fn from_ptr(ptr: *mut ErlHeapFragment) -> Option<Self> {
        NonNull::new(ptr).map(Self)
    }

    /// The fragment whose words start at `mem`.
    ///
    /// Contract: `mem` is the `mem` of a live fragment.
    #[inline(always)]
    pub(crate) fn from_mem(mem: *mut u64) -> Self {
        let header = mem
            .cast::<u8>()
            .wrapping_sub(HEAP_FRAG_MEM_OFFSET)
            .cast::<ErlHeapFragment>();
        Self(NonNull::new(header).expect("heap fragment words follow a header"))
    }

    /// `new_message_buffer(size)` with `used_size` set to `used` (`ERTS_INIT_HEAP_FRAG`): an
    /// `ERTS_ALC_T_HEAP_FRAG` block of `ERTS_HEAP_FRAG_SIZE(size)` bytes, unlinked, with an
    /// empty off-heap list. The words are not initialized.
    // Port of erts/emulator/beam/erl_message.c:69 (new_message_buffer) and
    // erl_message.h (ERTS_INIT_HEAP_FRAG), OTP-29.1.1.
    pub(crate) fn new_message_buffer(size: usize, used: usize) -> Self {
        debug_assert!(used <= size);
        let layout = Layout::new::<ErlHeapFragment>()
            .extend(Layout::array::<u64>(size).expect("heap fragment size fits"))
            .expect("heap fragment size fits")
            .0
            .pad_to_align();
        let Ok(block) = arinsal_alloc::typed::heap_frag_alloc(layout.size()) else {
            handle_alloc_error(layout)
        };
        let frag = Self(block.cast::<ErlHeapFragment>());
        // `ERTS_INIT_HEAP_FRAG`: the fresh block is the caller's alone.
        frag.store(NEXT, 0);
        frag.store(OFF_HEAP_FIRST, 0);
        frag.store(OFF_HEAP_OVERHEAD, 0);
        frag.store(ALLOC_SIZE, size as u64);
        frag.store(USED_SIZE, used as u64);
        frag
    }

    /// `ERTS_HEAP_ALLOC(alloc_type, ERTS_HEAP_FRAG_SIZE(size))` and `ERTS_INIT_HEAP_FRAG`: the
    /// fragments of an `ErtsHeapFactory` in `FACTORY_TMP` or `FACTORY_HEAP_FRAGS` mode.
    // Port of erts/emulator/beam/erl_message.c:1376-1440 (erts_reserve_heap__) and
    // beam_file.c:1350-1359 (new_literal_fragment), OTP-29.1.1.
    fn new_tmp_buffer(size: usize, used: usize, alloc_type: ErtsAlcType) -> Self {
        debug_assert!(used <= size);
        let words = HEAP_FRAG_MEM_OFFSET
            .checked_div(std::mem::size_of::<u64>())
            .and_then(|header| header.checked_add(size))
            .expect("temporary heap fragment allocation size fits");
        let mut block = AllocBlock::new(alloc_type, words).expect("temporary heap fragment");
        let pointer = block.as_mut_ptr().cast::<ErlHeapFragment>();
        let frag = Self(NonNull::new(pointer).expect("temporary heap fragment is allocated"));
        frag.store(NEXT, 0);
        frag.store(OFF_HEAP_FIRST, 0);
        frag.store(OFF_HEAP_OVERHEAD, 0);
        frag.store(ALLOC_SIZE, size as u64);
        frag.store(USED_SIZE, used as u64);
        let transferred = block.into_raw();
        assert_eq!(transferred.as_ptr().cast::<ErlHeapFragment>(), pointer);
        frag
    }

    /// `ERTS_HEAP_FREE(alloc_type, bp, ERTS_HEAP_FRAG_SIZE(bp->alloc_size))` of a
    /// [`Self::new_tmp_buffer`] fragment.
    // Port of erts/emulator/beam/erl_message.c:1618-1627 (`erts_factory_undo`) and
    // beam_file.c:1361-1371 (free_literal_fragment), OTP-29.1.1.
    fn free_tmp_buffer(self, alloc_type: ErtsAlcType) {
        let words = (HEAP_FRAG_MEM_OFFSET / std::mem::size_of::<u64>())
            .checked_add(self.alloc_size())
            .expect("temporary heap fragment allocation size fits");
        let pointer = self.0.cast::<u8>();
        // SAFETY: this fragment was transferred from one `AllocBlock::new(alloc_type, words)`,
        // remains on the unique factory or literal fragment chain, and is removed before freeing.
        drop(unsafe { AllocBlock::from_raw(pointer, alloc_type, words) });
    }

    /// The header word at byte offset `field`; the handle names a live fragment.
    #[inline(always)]
    fn load(self, field: usize) -> u64 {
        crate::raw::load(self.0.as_ptr() as usize + field)
    }

    /// Writes the header word at byte offset `field`; the list owner is the caller.
    #[inline(always)]
    fn store(self, field: usize, value: u64) {
        crate::raw::store(self.0.as_ptr() as usize + field, value);
    }

    #[inline(always)]
    pub(crate) fn as_ptr(self) -> *mut ErlHeapFragment {
        self.0.as_ptr()
    }

    /// `bp->mem`.
    #[inline(always)]
    pub(crate) fn mem(self) -> *mut u64 {
        self.0
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(HEAP_FRAG_MEM_OFFSET)
            .cast::<u64>()
    }

    /// `bp->next`.
    #[inline(always)]
    pub(crate) fn next(self) -> *mut ErlHeapFragment {
        self.load(NEXT) as *mut ErlHeapFragment
    }

    #[inline(always)]
    pub(crate) fn set_next(self, next: *mut ErlHeapFragment) {
        self.store(NEXT, next as u64);
    }

    /// `bp->alloc_size`.
    #[inline(always)]
    pub(crate) fn alloc_size(self) -> usize {
        self.load(ALLOC_SIZE) as usize
    }

    /// `bp->used_size`.
    #[inline(always)]
    pub(crate) fn used_size(self) -> usize {
        self.load(USED_SIZE) as usize
    }

    #[inline(always)]
    pub(crate) fn set_used_size(self, used: usize) {
        debug_assert!(used <= self.alloc_size());
        self.store(USED_SIZE, used as u64);
    }

    /// Whether the fragment has off-heap objects of its own (`bp->off_heap.first`).
    #[inline]
    pub(crate) fn has_off_heap(self) -> bool {
        self.load(OFF_HEAP_FIRST) != 0
    }

    #[inline(always)]
    pub(crate) fn off_heap_first(self) -> usize {
        self.load(OFF_HEAP_FIRST) as usize
    }
}

/// `ErtsHeapFactory` with `mode == FACTORY_TMP`: its head is the linked TMP `ErlHeapFragment` list.
/// `'a` borrows a block the caller gave `erts_factory_tmp_init`.
// Port of erts/emulator/beam/erl_message.c:1346-1357, 1371-1440, 1543-1627, OTP-29.1.1.
pub struct TemporaryHeapFactory<'a> {
    heap_frags: *mut ErlHeapFragment,
    hp: *mut u64,
    hp_end: *mut u64,
    alloc_type: ErtsAlcType,
    /// The `erts_alloc`ed initial block, freed with the factory.
    _owned_block: Option<AllocBlock>,
    off_heap_saved: ErlOffHeap,
    borrowed_block: PhantomData<&'a mut [MaybeUninit<u64>]>,
}

impl Default for TemporaryHeapFactory<'_> {
    fn default() -> Self {
        Self::init(std::ptr::null_mut(), 0, ErtsAlcType::TMP, None)
    }
}

impl<'a> TemporaryHeapFactory<'a> {
    /// `erts_factory_tmp_init(factory, NULL, 0, ERTS_ALC_T_TMP)`.
    pub fn new() -> Self {
        Self::default()
    }

    /// `erts_factory_tmp_init(factory, hp, size, atype)` over a block of the caller (a stack
    /// `TmpHeap`).
    // Port of erts/emulator/beam/erl_message.c (erts_factory_tmp_init), OTP-29.1.1.
    pub fn tmp_init(block: &'a mut [MaybeUninit<u64>], alloc_type: ErtsAlcType) -> Self {
        let hp = block.as_mut_ptr().cast::<u64>();
        Self::init(hp, block.len(), alloc_type, None)
    }

    /// `erts_factory_tmp_init(factory, erts_alloc(atype, words), words, atype)`, the block
    /// freed with the factory.
    // Port of erts/emulator/beam/erl_message.c (erts_factory_tmp_init) and its callers in io.c
    // (driver_deliver_term), dist.c (erts_net_message) and external.c
    // (transcode_decode_ctl_msg), OTP-29.1.1.
    pub fn with_alloc_block(words: usize, alloc_type: ErtsAlcType) -> Self {
        let mut buffer = AllocBlock::new(alloc_type, words).expect("erts_alloc of a factory block");
        let hp = buffer.as_mut_ptr();
        Self::init(hp, words, alloc_type, Some(buffer))
    }

    fn init(
        hp: *mut u64,
        words: usize,
        alloc_type: ErtsAlcType,
        buffer: Option<AllocBlock>,
    ) -> Self {
        Self {
            heap_frags: std::ptr::null_mut(),
            hp,
            hp_end: hp.wrapping_add(words),
            alloc_type,
            _owned_block: buffer,
            off_heap_saved: ErlOffHeap::default(),
            borrowed_block: PhantomData,
        }
    }

    fn produce(&mut self, need: usize, extra: usize) -> *mut u64 {
        let need_end = self.hp.wrapping_add(need);
        if !self.hp.is_null() && (need_end as usize) <= self.hp_end as usize {
            let hp = self.hp;
            self.hp = need_end;
            return hp;
        }

        if let Some(fragment) = HeapFrag::from_ptr(self.heap_frags) {
            let mem = fragment.mem();
            assert!((self.hp as usize) >= (mem as usize));
            assert!((self.hp as usize) <= (self.hp_end as usize));
            assert_eq!(self.hp_end, mem.wrapping_add(fragment.alloc_size()));
            let used = (self.hp as usize - mem as usize) / std::mem::size_of::<u64>();
            fragment.set_used_size(used);
            if used == 0 {
                self.heap_frags = fragment.next();
                fragment.set_next(std::ptr::null_mut());
                assert!(!fragment.has_off_heap());
                fragment.free_tmp_buffer(self.alloc_type);
            }
        }

        let size = need
            .checked_add(extra)
            .expect("erts temporary heap fragment size");
        let fragment = HeapFrag::new_tmp_buffer(size, size, self.alloc_type);
        fragment.set_next(self.heap_frags);
        self.heap_frags = fragment.as_ptr();
        self.hp = fragment.mem().wrapping_add(need);
        self.hp_end = fragment.mem().wrapping_add(size);
        fragment.mem()
    }
}

impl Drop for TemporaryHeapFactory<'_> {
    fn drop(&mut self) {
        crate::gc::release_off_heap_chain(self.off_heap_saved.first);
        // `erts_factory_undo`: `ASSERT(bp->off_heap.first == NULL)` for every fragment.
        while let Some(fragment) = HeapFrag::from_ptr(self.heap_frags) {
            self.heap_frags = fragment.next();
            debug_assert!(!fragment.has_off_heap());
            fragment.free_tmp_buffer(self.alloc_type);
        }
    }
}

impl HeapAlloc for TemporaryHeapFactory<'_> {
    // `factory->hp` moves back inside the current block.
    // Port of erts/emulator/beam/erl_message.c (erts_reserve_heap__, FACTORY_TMP), OTP-29.1.1.
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.hp, endp);
            self.hp = ptr;
        }
    }

    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.produce(words, 200))
    }

    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.produce(words, 0)
    }

    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        self.produce(words, extra)
    }

    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.produce(words, extra))
    }

    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<OwnedBinaryRef>,
    ) {
        // `factory->off_heap = &factory->off_heap_saved`: the fragments have none.
        let ohp = &mut self.off_heap_saved;
        crate::heap::store(bin_ref.wrapping_add(2), ohp.first as u64);
        ohp.first = bin_ref.addr();
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        ohp.overhead = ohp.overhead.saturating_add(overhead_words);
    }

    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        drop(binary);
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        crate::heap::link_node_thing(&mut self.off_heap_saved.first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: MagicBin) {
        let ohp = &mut self.off_heap_saved;
        crate::heap::link_magic_thing(&mut ohp.first, &mut ohp.overhead, thing, owner);
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

/// The `heap_fragments` list of a loader literal (`BeamFile_LiteralEntry`): the
/// `ERTS_ALC_T_PREPARED_CODE` fragments the literal was built on, newest first, null when the
/// literal needs no heap. The owner frees it with [`LiteralFragments::free`].
// Port of erts/emulator/beam/beam_file.h (BeamFile_LiteralEntry.heap_fragments), OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct LiteralFragments(*mut ErlHeapFragment);

impl LiteralFragments {
    /// No fragment.
    pub const NULL: Self = Self(std::ptr::null_mut());

    /// Whether the literal has no fragment.
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// `erts_used_frag_sz(bp)`: the used words of every fragment of the list.
    // Port of erts/emulator/beam/erl_message.h:637-645 (erts_used_frag_sz), OTP-29.1.1.
    pub fn used_frag_sz(self) -> usize {
        iter(self.0).map(HeapFrag::used_size).sum()
    }

    /// `(bp->mem, bp->used_size)` of each fragment, newest first.
    pub(crate) fn areas(self) -> impl Iterator<Item = (usize, usize)> {
        iter(self.0).map(|frag| (frag.mem() as usize, frag.used_size()))
    }

    /// `bp->off_heap.first = NULL` of each fragment: `move_one_frag` relinked its off-heap
    /// objects into the destination's list.
    // Port of erts/emulator/beam/copy.c (move_one_frag), OTP-29.1.1.
    pub(crate) fn forget_off_heap(self) {
        for frag in iter(self.0) {
            frag.store(OFF_HEAP_FIRST, 0);
            frag.store(OFF_HEAP_OVERHEAD, 0);
        }
    }

    /// `free_literal_fragment(fragment)`: releases the off-heap objects of each fragment and
    /// frees it; the list is null afterwards.
    // Port of erts/emulator/beam/beam_file.c:1361-1371 (free_literal_fragment), OTP-29.1.1.
    pub fn free(&mut self) {
        free_heap_frags(
            std::mem::replace(&mut self.0, std::ptr::null_mut()),
            ErtsAlcType::PREPARED_CODE,
        );
    }
}

/// `erts_cleanup_offheap(&bp->off_heap)` and `ERTS_HEAP_FREE(alloc_type, bp, ...)` of each
/// fragment of the list at `head`.
fn free_heap_frags(head: *mut ErlHeapFragment, alloc_type: ErtsAlcType) {
    let mut bp = HeapFrag::from_ptr(head);
    while let Some(frag) = bp {
        bp = HeapFrag::from_ptr(frag.next());
        crate::gc::release_off_heap_chain(frag.off_heap_first());
        frag.free_tmp_buffer(alloc_type);
    }
}

/// `ErtsHeapFactory` with `mode == FACTORY_HEAP_FRAGS`: the words come from `heap_frags`, a
/// list of `alloc_type` fragments, newest first; off-heap objects go to `off_heap`, the list
/// of the fragment the factory was initialized with. Dropping an unclosed factory is
/// `erts_factory_undo`.
// Port of erts/emulator/beam/erl_message.c:1198-1214 (erts_factory_heap_frag_init),
// 1371-1440 (erts_reserve_heap__) and 1445-1500 (erts_factory_close), OTP-29.1.1.
pub struct HeapFragsFactory {
    heap_frags: *mut ErlHeapFragment,
    hp: *mut u64,
    hp_end: *mut u64,
    /// The fragment whose `off_heap` is `factory->off_heap`.
    off_heap: HeapFrag,
    alloc_type: ErtsAlcType,
}

impl HeapFragsFactory {
    /// `erts_factory_heap_frag_init(&factory, new_literal_fragment(size))` with
    /// `factory.alloc_type = ERTS_ALC_T_PREPARED_CODE`: a factory over one fresh
    /// `ERTS_ALC_T_PREPARED_CODE` fragment of `size` words.
    // Port of erts/emulator/beam/beam_file.c:1350-1359 (new_literal_fragment) and 1432-1435
    // (parse_decompressed_literals), OTP-29.1.1.
    pub fn new_literal_fragment(size: usize) -> Self {
        let alloc_type = ErtsAlcType::PREPARED_CODE;
        // `ERTS_INIT_HEAP_FRAG(bp, size, size)`.
        let bp = HeapFrag::new_tmp_buffer(size, size, alloc_type);
        Self {
            heap_frags: bp.as_ptr(),
            hp: bp.mem(),
            hp_end: bp.mem().wrapping_add(size),
            off_heap: bp,
            alloc_type,
        }
    }

    /// `erts_factory_close(&factory)`: `used_size` of the current fragment set from `hp`;
    /// the fragments go to the caller (`factory.heap_frags`).
    // Port of erts/emulator/beam/erl_message.c:1445-1500 (erts_factory_close,
    // FACTORY_HEAP_FRAGS), OTP-29.1.1.
    pub fn close(mut self) -> LiteralFragments {
        if let Some(bp) = HeapFrag::from_ptr(self.heap_frags) {
            debug_assert!(self.hp >= bp.mem() && self.hp <= self.hp_end);
            bp.set_used_size((self.hp as usize - bp.mem() as usize) / std::mem::size_of::<u64>());
        }
        LiteralFragments(std::mem::replace(
            &mut self.heap_frags,
            std::ptr::null_mut(),
        ))
    }

    /// `erts_reserve_heap__(factory, need, xtra)` in `FACTORY_HEAP_FRAGS` mode.
    // Port of erts/emulator/beam/erl_message.c:1376-1440 (erts_reserve_heap__), OTP-29.1.1.
    fn produce(&mut self, need: usize, extra: usize) -> *mut u64 {
        let need_end = self.hp.wrapping_add(need);
        if (need_end as usize) <= self.hp_end as usize {
            let hp = self.hp;
            self.hp = need_end;
            return hp;
        }
        let mut replace_oh = false;
        if let Some(bp) = HeapFrag::from_ptr(self.heap_frags) {
            let used = (self.hp as usize - bp.mem() as usize) / std::mem::size_of::<u64>();
            bp.set_used_size(used);
            if used == 0 {
                self.heap_frags = bp.next();
                bp.set_next(std::ptr::null_mut());
                debug_assert!(!bp.has_off_heap());
                replace_oh = bp == self.off_heap;
                bp.free_tmp_buffer(self.alloc_type);
            }
        }
        let size = need.checked_add(extra).expect("heap fragment size fits");
        let bp = HeapFrag::new_tmp_buffer(size, size, self.alloc_type);
        bp.set_next(self.heap_frags);
        self.heap_frags = bp.as_ptr();
        if replace_oh {
            self.off_heap = bp;
        }
        self.hp = bp.mem().wrapping_add(need);
        self.hp_end = bp.mem().wrapping_add(size);
        bp.mem()
    }

    /// `factory->off_heap`.
    fn off_heap(&mut self) -> &mut ErlOffHeap {
        // SAFETY: `off_heap` is a live fragment of `heap_frags`, which this factory owns
        // exclusively until it is closed; `&mut self` keeps the borrow unique.
        unsafe { &mut (*self.off_heap.as_ptr()).off_heap }
    }
}

impl Drop for HeapFragsFactory {
    // Port of erts/emulator/beam/erl_message.c:1580-1617 (erts_factory_undo,
    // FACTORY_HEAP_FRAGS), OTP-29.1.1.
    fn drop(&mut self) {
        free_heap_frags(
            std::mem::replace(&mut self.heap_frags, std::ptr::null_mut()),
            self.alloc_type,
        );
    }
}

impl HeapAlloc for HeapFragsFactory {
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.hp, endp);
            self.hp = ptr;
        }
    }

    fn alloc(&mut self, words: usize) -> Option<*mut u64> {
        Some(self.produce(words, 200))
    }

    fn alloc_halloc(&mut self, words: usize) -> *mut u64 {
        self.produce(words, 0)
    }

    fn alloc_halloc_with_extra(&mut self, words: usize, extra: usize) -> *mut u64 {
        self.produce(words, extra)
    }

    fn alloc_with_extra(&mut self, words: usize, extra: usize) -> Option<*mut u64> {
        Some(self.produce(words, extra))
    }

    fn retain_binary(&mut self, binary: Arc<RefcBinary>) {
        drop(binary);
    }

    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        _writable: bool,
        overhead_words: u64,
        owner: Option<OwnedBinaryRef>,
    ) {
        let ohp = self.off_heap();
        crate::heap::store(bin_ref.wrapping_add(2), ohp.first as u64);
        ohp.first = bin_ref.addr();
        if let Some(owner) = owner {
            owner.transfer_to_bin_ref(bin_ref);
        }
        ohp.overhead = ohp.overhead.saturating_add(overhead_words);
    }

    fn retain_writable_binary(&mut self, binary: Arc<WritableBinary>) {
        drop(binary);
    }

    fn supports_writable_binary(&self) -> bool {
        true
    }

    fn link_node(&mut self, thing: *mut u64, node: Node) {
        crate::heap::link_node_thing(&mut self.off_heap().first, thing, node);
    }

    fn link_magic_ref(&mut self, thing: *mut u64, owner: MagicBin) {
        let ohp = self.off_heap();
        crate::heap::link_magic_thing(&mut ohp.first, &mut ohp.overhead, thing, owner);
    }

    fn supports_magic(&self) -> bool {
        true
    }
}

/// `ErtsHeapFactory` after `erts_factory_dummy_init` (`mode == FACTORY_CLOSED`): a decode of
/// a term that needs no heap words (`erts_decode_ext_size` 0) uses it; any allocation is the
/// `erts_reserve_heap__` abort of an invalid factory mode.
// Port of erts/emulator/beam/erl_message.c:1362-1365 (erts_factory_dummy_init) and
// 1393-1396 (erts_reserve_heap__, FACTORY_CLOSED), OTP-29.1.1.
pub struct DummyHeapFactory;

impl HeapAlloc for DummyHeapFactory {
    fn alloc(&mut self, _words: usize) -> Option<*mut u64> {
        panic!("Invalid factory mode {}", "FACTORY_CLOSED")
    }

    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        assert_eq!(endp, ptr, "Invalid factory mode FACTORY_CLOSED");
    }

    fn retain_binary(&mut self, _binary: Arc<RefcBinary>) {
        panic!("Invalid factory mode {}", "FACTORY_CLOSED")
    }

    fn link_node(&mut self, _thing: *mut u64, _node: Node) {
        panic!("Invalid factory mode {}", "FACTORY_CLOSED")
    }
}

/// Iterator over a fragment list from its head along `next`.
pub(crate) struct HeapFragIter(*mut ErlHeapFragment);

impl Iterator for HeapFragIter {
    type Item = HeapFrag;

    #[inline]
    fn next(&mut self) -> Option<HeapFrag> {
        let frag = HeapFrag::from_ptr(self.0)?;
        self.0 = frag.next();
        Some(frag)
    }
}

/// The fragments of the list starting at `head`, newest first.
///
/// Contract: `head` is null or a live list that does not change during the walk.
#[inline]
pub(crate) fn iter(head: *mut ErlHeapFragment) -> HeapFragIter {
    HeapFragIter(head)
}

/// Release the off-heap references before freeing the fragments that store their headers.
///
/// Contract: `bp` is the head of a list nothing else refers to any more.
// Port of erts/emulator/beam/erl_message.c (erts_factory_undo, free_message_buffer), OTP-29.1.1.
pub(crate) fn free_message_buffer(bp: HeapFrag) {
    // A message factory keeps its off-heap anchor in the initial fragment while prepending
    // new fragments. Its list can therefore refer to headers in any fragment in the chain.
    for frag in iter(bp.as_ptr()) {
        crate::gc::release_off_heap_chain(frag.off_heap_first());
    }
    let mut bp = Some(bp);
    while let Some(frag) = bp {
        bp = HeapFrag::from_ptr(frag.next());
        arinsal_alloc::typed::heap_frag_free(frag.0.cast());
    }
}

/// The head of the `c_p->mbuf` list, which owns its fragments: dropping it frees them.
#[repr(transparent)]
pub struct MbufList(*mut ErlHeapFragment);

impl MbufList {
    /// `NULL`.
    pub(crate) const EMPTY: Self = Self(std::ptr::null_mut());

    /// Take ownership of a chain of standalone heap fragments.
    pub(crate) fn from_head(head: *mut ErlHeapFragment) -> Self {
        Self(head)
    }

    /// `c_p->mbuf`.
    #[inline(always)]
    pub(crate) fn head(&self) -> Option<HeapFrag> {
        HeapFrag::from_ptr(self.0)
    }

    #[inline(always)]
    pub(crate) fn as_ptr(&self) -> *mut ErlHeapFragment {
        self.0
    }

    /// The head address saved in `c_p->live_hf_end` across a BIF call.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:598, OTP-29.1.1.
    #[inline(always)]
    pub fn head_addr(&self) -> usize {
        self.0.addr()
    }

    /// Whether `c_p->mbuf` is null.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.0.is_null()
    }

    /// `bp->next = MBUF(p); MBUF(p) = bp;`.
    #[inline(always)]
    pub(crate) fn push(&mut self, bp: HeapFrag) {
        bp.set_next(self.0);
        self.0 = bp.as_ptr();
    }

    /// Take the whole list, leaving `NULL`.
    #[inline(always)]
    pub(crate) fn take(&mut self) -> Self {
        Self(std::mem::replace(&mut self.0, std::ptr::null_mut()))
    }

    /// Splice `other` in front of this list (erts_flush_dirty_shadow_proc).
    pub(crate) fn prepend(&mut self, other: Self) {
        let Some(first) = HeapFrag::from_ptr(other.0) else {
            return;
        };
        let mut last = first;
        while let Some(next) = HeapFrag::from_ptr(last.next()) {
            last = next;
        }
        self.prepend_with_tail(other, last);
    }

    /// Link the tail of the incoming buffers to the former `MBUF(p)`.
    // Port of erts/emulator/beam/erl_message.c:586-587 (erts_link_mbuf_to_proc), OTP-29.1.1.
    pub(crate) fn prepend_with_tail(&mut self, mut other: Self, last: HeapFrag) {
        last.set_next(self.0);
        self.0 = std::mem::replace(&mut other.0, std::ptr::null_mut());
    }

    /// Free the fragments from the head up to `keep` (not included), which becomes the head:
    /// the rollback of `erts_factory_undo`.
    pub(crate) fn free_until(&mut self, keep: *mut ErlHeapFragment) {
        while self.0 != keep {
            let Some(frag) = HeapFrag::from_ptr(self.0) else {
                return;
            };
            self.0 = frag.next();
            frag.set_next(std::ptr::null_mut());
            free_message_buffer(frag);
        }
    }

    /// The fragments, newest first.
    #[inline]
    pub(crate) fn iter(&self) -> HeapFragIter {
        iter(self.0)
    }
}

impl Default for MbufList {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl Drop for MbufList {
    fn drop(&mut self) {
        if let Some(head) = self.head() {
            free_message_buffer(head);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_fragment_factory_grows_and_moves_into_one_area() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        // A list of 40 cons cells and a refc binary (an off-heap object) on a fragment of
        // only 4 words: `erts_reserve_heap__` chains newer fragments in front.
        let mut factory = HeapFragsFactory::new_literal_fragment(4);
        let text = "a literal list longer than its first fragment";
        let mut builder = crate::TermBuilder::new(&mut factory);
        let list = builder.string_to_list(text);
        let binary = builder.binary(&[7u8; 200]);
        let mut value = builder.tuple(&[list, binary]).unwrap();
        let mut fragments = factory.close();
        assert!(!HeapFrag::from_ptr(fragments.0).unwrap().next().is_null());
        let used = fragments.used_frag_sz();
        assert!(used >= 2 * text.len());
        let expected = crate::to_owned(value).unwrap();
        let area = crate::move_literal_entries(&mut [(fragments, &mut value)]);
        assert!(iter(fragments.0).all(|frag| !frag.has_off_heap()));
        fragments.free();
        assert!(fragments.is_null());
        assert_eq!(crate::to_owned(value).unwrap(), expected);
        drop(area);
    }

    #[test]
    fn an_unclosed_literal_factory_frees_its_fragments() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut factory = HeapFragsFactory::new_literal_fragment(2);
        crate::TermBuilder::new(&mut factory).binary(&[1u8; 100]);
        drop(factory);
    }

    #[test]
    fn a_record_literal_fits_its_tmp_size_block() {
        crate::init_term_test_runtime();
        let atom = |text: &str| crate::global_atoms().intern(text).unwrap();
        for num_fields in 0..6u32 {
            let words = crate::native_record_literal_words(num_fields as usize);
            let mut factory = TemporaryHeapFactory::with_alloc_block(words, ErtsAlcType::TMP);
            let fields: Vec<_> = (0..num_fields)
                .map(|i| (atom(&format!("field_{}", 9 - i)), Some(crate::Term::NIL)))
                .collect();
            crate::TermBuilder::new(&mut factory)
                .native_record_literal(atom("module"), atom("record"), true, &fields)
                .unwrap();
            assert!(
                factory.heap_frags.is_null(),
                "{num_fields} fields grew the block"
            );
        }
    }

    #[test]
    fn new_message_buffer_initializes_the_header() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let bp = HeapFrag::new_message_buffer(10, 4);
        assert_eq!(bp.alloc_size(), 10);
        assert_eq!(bp.used_size(), 4);
        assert!(bp.next().is_null());
        assert!(!bp.has_off_heap());
        assert_eq!(HeapFrag::from_mem(bp.mem()), bp);
        assert_eq!(
            bp.mem() as usize - bp.as_ptr() as usize,
            HEAP_FRAG_MEM_OFFSET
        );
        free_message_buffer(bp);
    }

    #[test]
    fn list_links_newest_first_and_frees_up_to_a_kept_fragment() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut list = MbufList::EMPTY;
        let a = HeapFrag::new_message_buffer(4, 1);
        let b = HeapFrag::new_message_buffer(4, 2);
        let c = HeapFrag::new_message_buffer(4, 3);
        list.push(a);
        list.push(b);
        list.push(c);
        let used: Vec<usize> = list.iter().map(HeapFrag::used_size).collect();
        assert_eq!(used, [3, 2, 1]);
        list.free_until(a.as_ptr());
        assert_eq!(list.head(), Some(a));
        assert_eq!(list.iter().count(), 1);

        let mut other = MbufList::EMPTY;
        other.push(HeapFrag::new_message_buffer(2, 2));
        other.push(HeapFrag::new_message_buffer(2, 1));
        list.prepend(other);
        let used: Vec<usize> = list.iter().map(HeapFrag::used_size).collect();
        assert_eq!(used, [1, 2, 1]);
        drop(list);
    }

    #[test]
    fn invalid_hfrag_ptr_is_erts_value() {
        assert_eq!(INVALID_HFRAG_PTR, usize::MAX - 7);
    }
}
